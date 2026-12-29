//! Desktop viewer (egui): machine list, details, quality, temporary links and
//! one native window per remote monitor, reopened where it was left.

use crate::codec::Frame;
use crate::config::{FilesSide, ScaleMode, ViewerConfig, load_json, save_json, viewer_dir};
use crate::grants::{TAG_COLORS, Tag, tag_rgb};
use crate::layout::{LayoutStore, WindowPlace, default_place};
use crate::net::{
    Api, ConnState, SessionHandle, ShellText, Target, TransferState, decode_preview, demo_preview,
    parse_link,
};
use crate::proto::{
    InputEvent, MonitorInfo, MouseButton, PowerAction, SessionMsg, monitor_fingerprint,
};
use crate::quality::{Codec, ColorDepth, Preset, Quality};
use crate::server::{MachineSummary, MachineView, Overview, SessionView, UserView};
use crate::tray::{Tray, TrayEvent, TrayStatus};
use crate::util::{human_duration, normalize_server_url, now_secs};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Vec2, ViewportBuilder, ViewportCommand, ViewportId,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ colours

const BG: Color32 = Color32::from_rgb(15, 18, 22);
const PANEL: Color32 = Color32::from_rgb(23, 27, 33);
const PANEL2: Color32 = Color32::from_rgb(30, 35, 43);
const LINE: Color32 = Color32::from_rgb(42, 49, 59);
const TEXT: Color32 = Color32::from_rgb(230, 233, 238);
const MUTED: Color32 = Color32::from_rgb(139, 149, 163);
const ACCENT: Color32 = Color32::from_rgb(53, 196, 166);
const AMBER: Color32 = Color32::from_rgb(242, 184, 75);
const DANGER: Color32 = Color32::from_rgb(239, 107, 107);
const OK: Color32 = Color32::from_rgb(79, 209, 139);

/// Hover text of the "Wake up" buttons.
const WAKE_HINT: &str = "Sends a Wake-on-LAN signal through another Farlink computer that is on in the same network. \
Works when Wake-on-LAN is switched on in the BIOS and the network card settings, over a cable (rarely over Wi-Fi)";
/// A computer whose "Locate" icon was just clicked (purple like the icon).
/// Computers added in the last day ([`crate::server::NEW_COMPUTER_SECS`]).
const NEW_PC: Color32 = Color32::from_rgb(92, 168, 255);
const LOCATE: Color32 = Color32::from_rgb(160, 104, 255);
/// "Sort by activity" while on (the red end of `activity::activity_rgb`).
const ACTIVITY: Color32 = Color32::from_rgb(240, 80, 64);

// ------------------------------------------------------------------ options

#[derive(Debug, Clone, Default)]
pub struct ViewerOptions {
    /// Draw ~120 frames, save the main window as PNG here, exit.
    pub screenshot: Option<PathBuf>,
    /// Show sample computers (no server needed).
    pub demo: bool,
    /// Open this temporary link right away.
    pub open_link: Option<String>,
    /// Start hidden in the tray (`--tray`, used when starting at login).
    pub start_hidden: bool,
}

/// Set when the app really quits (tray "Quit", restart after an update):
/// closing the main window otherwise only hides it to the tray.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// This program's file, read once at start. Later `current_exe` names the
/// moved-aside old file (`farlink.old`) or `(deleted)` once an update has
/// replaced it, and "Restart" must start the new one. For the per-user copy
/// (`update::user_copy`) it is the installed program that started it, which
/// starts the newest version.
static EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

fn app_exe() -> std::io::Result<PathBuf> {
    EXE.get_or_init(|| {
        std::env::var_os(crate::update::LAUNCHER_ENV)
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
    })
    .clone()
    .ok_or_else(|| std::io::Error::other("program path unknown"))
}

/// Set on the app started by [`restart_app`]: it waits for the old one to
/// let go of the app lock (`instance::AppLock`) instead of showing it.
pub const RESTART_ENV: &str = "FARLINK_RESTARTED";

/// `lock` = this is the only app (`instance::AppLock`): it answers later
/// starts, which show the main window or open a temporary link.
pub fn run(opts: ViewerOptions, lock: Option<crate::instance::AppLock>) -> eframe::Result<()> {
    let _ = app_exe();
    let native = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(format!("Farlink {}", crate::VERSION))
            .with_app_id("farlink") // X11 WM_CLASS / Wayland app id: matches farlink.desktop
            .with_inner_size([MAIN_WIDTH, 760.0])
            .with_min_inner_size(MAIN_MIN)
            .with_icon(Arc::new(egui::IconData {
                rgba: crate::tray::icon::rgba(256),
                width: 256,
                height: 256,
            })),
        ..Default::default()
    };
    eframe::run_native(
        "Farlink",
        native,
        Box::new(move |cc| {
            let mut app = ViewerApp::new(&cc.egui_ctx, opts);
            if let Some(lock) = lock {
                let ctx = cc.egui_ctx.clone();
                match lock.serve(move || ctx.request_repaint()) {
                    Ok(rx) => app.later_starts = Some(rx),
                    Err(e) => log::warn!("answering later starts: {e}"),
                }
                app.app_lock = Some(lock);
            }
            Ok(Box::new(app))
        }),
    )
}

/// How much bigger than egui's own size all text in the app is drawn.
const TEXT_SCALE: f32 = 1.2;
/// Below this many computers the list has no search box and no "online of" count.
const FEW_COMPUTERS: usize = 5;

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = PANEL;
    v.extreme_bg_color = BG;
    v.faint_bg_color = PANEL2;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = ACCENT.linear_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.hyperlink_color = ACCENT;
    v.widgets.inactive.weak_bg_fill = PANEL2;
    v.widgets.inactive.bg_fill = PANEL2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(38, 44, 54);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(44, 52, 64);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(7);
    }
    // Always dark, whatever the system's theme: egui follows a light Windows
    // theme by default, and `set_visuals` alone styles only the theme active
    // at that moment, so buttons and headings came out light on Windows.
    ctx.set_theme(egui::ThemePreference::Dark);
    // Ctrl + / Ctrl - / Ctrl 0 never resize the app (egui's default): they
    // are pressed for the remote computer.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.all_styles_mut(|s| s.visuals = v.clone());
    // All text 20% bigger: scaling the fonts themselves also covers every
    // hard-coded `.size(..)` / `FontId`, and leaves the remote picture alone.
    let mut fonts = egui::FontDefinitions::default();
    for data in fonts.font_data.values_mut() {
        Arc::make_mut(data).tweak.scale *= TEXT_SCALE;
    }
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 7.0);
        s.spacing.button_padding = Vec2::new(11.0, 5.0);
        s.spacing.interact_size.y = 26.0;
    });
}

// ------------------------------------------------------------------ background jobs

// ------------------------------------------------------------------ in the background

/// While nobody uses the app (no window focused, see [`note_in_use`]), remote
/// pictures are drawn at most this often: still fine to keep an eye on.
const BACKGROUND_FRAME: Duration = Duration::from_millis(100);
/// Between two pictures of an animation (only while the app is in use).
const ANIMATION_FRAME: Duration = Duration::from_millis(33);
/// The mouse used over a remote picture counts as use for this long, also in
/// a window without focus.
const MOUSE_USE: Duration = Duration::from_secs(2);

fn in_use_id() -> egui::Id {
    egui::Id::unique("farlink-in-use")
}

/// Does any window of the app have the focus? (Unknown counts as yes.) Only
/// the main window's frame knows about all windows: see [`note_in_use`].
fn any_window_focused(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.raw
            .viewports
            .values()
            .any(|v| v.focused.unwrap_or(true))
    })
}

/// Remembers, once per frame, whether someone uses the app now.
fn note_in_use(ctx: &egui::Context, on: bool) {
    ctx.data_mut(|d| d.insert_temp(in_use_id(), on));
}

/// Does someone use the app now? Otherwise animations rest, and nothing is
/// drawn or fetched more often than needed.
fn app_in_use(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp(in_use_id())).unwrap_or(true)
}

/// Draw again soon for an animation: not at all in the background.
fn animate(ctx: &egui::Context, every: Duration) {
    if app_in_use(ctx) {
        ctx.request_repaint_after(every);
    }
}

/// Something new came from a remote computer (called on its network thread):
/// draw it now, or within [`BACKGROUND_FRAME`] while the app is not in use.
fn repaint_for_session(ctx: &egui::Context) {
    if app_in_use(ctx) {
        ctx.request_repaint();
    } else {
        ctx.request_repaint_after_for(BACKGROUND_FRAME, ViewportId::ROOT);
    }
}

/// egui's spinner redraws the window all the time: in the background a still
/// ring of the same size stands in for it.
fn spinner(ui: &mut egui::Ui) {
    if app_in_use(ui.ctx()) {
        ui.spinner();
        return;
    }
    let size = ui.style().spacing.interact_size.y;
    let (r, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter()
        .circle_stroke(r.center(), size / 2.0 - 2.0, Stroke::new(3.0, MUTED));
}

type Job<T> = Arc<Mutex<Option<Result<T, String>>>>;

fn spawn_job<T: Send + 'static>(
    ctx: &egui::Context,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Job<T> {
    let job: Job<T> = Arc::new(Mutex::new(None));
    let j = job.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let r = f().map_err(|e| format!("{e:#}"));
        *j.lock().unwrap() = Some(r);
        ctx.request_repaint();
    });
    job
}

fn take_job<T>(job: &mut Option<Job<T>>) -> Option<Result<T, String>> {
    let r = job.as_ref()?.lock().unwrap().take();
    if r.is_some() {
        *job = None;
    }
    r
}

// ------------------------------------------------------------------ sessions

struct OpenSession {
    id: u64,
    handle: SessionHandle,
    /// Machine id (admin) — window positions are remembered under this key.
    machine_id: Option<String>,
    key: Option<String>,
    name: String,
    quality: Quality,
    textures: HashMap<u8, (egui::TextureHandle, u64)>,
    builders: HashMap<u8, ViewportBuilder>,
    mods: egui::Modifiers,
    scroll_acc: Vec2,
    /// Screens in full screen that were maximised before: GNOME ignores
    /// "leave full screen" for a maximised window, so it is un-maximised on
    /// the way in and maximised again on the way out.
    max_before_fullscreen: HashSet<u8>,
    minimized: HashSet<u8>,
    /// Bring this connection's screen windows to the front (Control on a
    /// computer that is already open); kept until its windows exist.
    raise: bool,
    /// Original size or fit to window (all screens of this session).
    scale: ScaleMode,
    /// The user picked another scale mode: remember it as the default.
    scale_changed: bool,
    /// Quality picked in one of this connection's windows: becomes the saved default.
    quality_changed: bool,
    /// Scale mode and "controls shown" each screen window was last drawn with
    /// (to resize on a switch).
    applied_scale: HashMap<u8, (ScaleMode, bool)>,
    /// Screen windows show only the picture (same for all of them; saved per
    /// computer under `key`: `ViewerConfig::hidden_controls`).
    controls_hidden: bool,
    /// `controls_hidden` was read from the settings for `key` (a temporary
    /// link's key is only known once it is live).
    controls_loaded: bool,
    /// The user hid or showed the controls: remember it, apply to every window.
    controls_changed: bool,
    /// Hidden controls brought back by resting the mouse at the top edge.
    reveal: HashMap<u8, Reveal>,
    /// Keyboard grabbed while Alt is held, so Alt+Tab reaches the remote
    /// computer (only when `hold` could not be had).
    alt_grab: Option<crate::keygrab::AltGrab>,
    /// The keyboard, held by the screen window (monitor index) whose picture
    /// has the mouse, so the Windows key & co. reach the remote computer.
    hold: Option<(u8, crate::keygrab::KeyboardHold)>,
    /// The holding window drew its picture this frame (else it is let go).
    hold_seen: bool,
    /// The holding window lost the focus at this time (grabbing briefly
    /// moves the focus out and back in).
    hold_unfocused: Option<Instant>,
    /// Holding failed for this window; tried again once the mouse leaves and comes back.
    hold_failed: Option<u8>,
    /// The Windows key is down (sent to the remote computer as "Meta").
    meta: bool,
    /// Last "watching these screens" sent to the helper.
    last_watch: Option<Vec<u8>>,
    /// Open file browser window, if any.
    files: Option<FilesView>,
    /// The speaker (mute) button clicked in a screen window (saved per computer).
    mute_toggled: bool,
    /// Screen windows that had the keyboard last frame (the local clipboard
    /// is shared when one gets it).
    focused: HashSet<u8>,
    /// When the mouse was last used over one of the pictures.
    mouse_used: Option<Instant>,
    /// Remote pointer shapes as textures (with their pictures, for size and hot spot).
    pointer_textures: HashMap<u32, (egui::TextureHandle, [u32; 4])>,
    /// Remote pointer position (virtual-desktop pixels) and shape id.
    remote_pointer: Option<(i32, i32, u32)>,
    /// Opened with "Files": no screen windows (the helper captures nothing),
    /// ends when the file browser is closed. "Show screens" turns it into a
    /// normal connection.
    files_only: bool,
    /// What the file browser remembers (from the settings; kept up to date
    /// while it is open): this computer's side and the remote computer's.
    files_local: FilesSide,
    files_remote: FilesSide,
    /// Opened with "Shell" (administrator): a shell window instead of
    /// screens, its own connection (several per computer are fine), ends
    /// when the window closes.
    shell: Option<ShellView>,
    /// Screens being recorded to a video (administrators: `can_record`).
    recordings: HashMap<u8, ScreenRecording>,
    /// "Rec" / "Stop rec" clicked in one of the screen windows: every
    /// screen starts or stops together.
    record_toggle: bool,
    /// An administrator's connection to a computer (not a temporary link):
    /// its screen windows offer "Record".
    can_record: bool,
}

/// A screen of a connection being recorded ([`crate::record`]).
struct ScreenRecording {
    rec: crate::record::Recording,
    /// What the last recorded picture showed: canvas generation + pointer.
    seen: Option<(u64, Option<(i32, i32, u32)>)>,
}

/// The input line of a shell window. What was typed is remembered only
/// while the window is open (Up/Down), never saved.
#[derive(Debug, Default)]
pub struct ShellView {
    /// "Shell 2" when a computer has several.
    number: u32,
    input: String,
    history: Vec<String>,
    /// Position in `history` while going back with Up (`None` = a new line).
    back: Option<usize>,
    /// The line being typed before going back in the history.
    draft: String,
    /// Put the keyboard on the input line.
    focus: bool,
    /// Show the end of the transcript (Enter was pressed).
    scroll_end: bool,
}

/// Most commands one shell window remembers.
const SHELL_HISTORY: usize = 500;

impl ShellView {
    fn new(number: u32) -> ShellView {
        ShellView {
            number,
            focus: true,
            ..Default::default()
        }
    }

    fn title(&self) -> String {
        if self.number > 1 {
            format!("Shell {}", self.number)
        } else {
            "Shell".into()
        }
    }

    /// Enter on the input line: the command to run (now remembered), if any.
    fn submit(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.input);
        self.back = None;
        self.draft.clear();
        if line.trim().is_empty() {
            return None;
        }
        if self.history.last() != Some(&line) {
            self.history.push(line.clone());
            if self.history.len() > SHELL_HISTORY {
                self.history.remove(0);
            }
        }
        Some(line)
    }

    /// Up: the command before.
    fn older(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let i = match self.back {
            None => {
                self.draft = self.input.clone();
                self.history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.back = Some(i);
        self.input = self.history[i].clone();
    }

    /// Down: the command after, then back to what was being typed.
    fn newer(&mut self) {
        let Some(i) = self.back else { return };
        if i + 1 < self.history.len() {
            self.back = Some(i + 1);
            self.input = self.history[i + 1].clone();
        } else {
            self.back = None;
            self.input = std::mem::take(&mut self.draft);
        }
    }
}

/// The shell helper answers the first question within this time, or is too
/// old to have a shell.
const SHELL_ANSWER: Duration = Duration::from_secs(6);

/// A shell window: transcript above, input line below. Returns true when closed.
fn shell_window(ui: &mut egui::Ui, s: &mut OpenSession) -> bool {
    if ui.ctx().input(|i| i.viewport().close_requested()) {
        return true;
    }
    let Some(view) = s.shell.as_mut() else {
        return true;
    };
    shell_ui(ui, view, &s.handle, s.id);
    false
}

/// The shell window's content (the session's id keeps widget ids apart).
fn shell_ui(ui: &mut egui::Ui, view: &mut ShellView, handle: &SessionHandle, id: u64) {
    let ctx = ui.ctx().clone();
    let (parts, prompt, running, cwd_known, silent, live, windows, powershell) = {
        let mut sh = handle.shared.lock().unwrap();
        let live = sh.state == ConnState::Live;
        let log = &mut sh.shell;
        let silent = log.cwd.is_none() && log.asked.is_some_and(|t| t.elapsed() > SHELL_ANSWER);
        (
            log.parts.clone(),
            log.prompt(),
            log.running.is_some(),
            log.cwd.is_some(),
            silent,
            live,
            log.windows(),
            log.powershell,
        )
    };
    if live && !cwd_known && handle.shared.lock().unwrap().shell.asked.is_none() {
        handle.shell_hello();
    }
    if !cwd_known && !silent {
        ctx.request_repaint_after(Duration::from_millis(500));
    }
    let mono = egui::FontId::monospace(13.0);
    let input_id = egui::Id::unique(("farlink-shell-input", id));
    let focused = ctx.memory(|m| m.has_focus(input_id));
    let mut stop = false;
    let mut end_input = false;
    if focused {
        ctx.input_mut(|i| {
            if !running {
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    view.older();
                }
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    view.newer();
                }
            } else {
                // Ctrl+C on an empty line stops the command (with text it copies).
                if view.input.is_empty() && i.events.iter().any(|e| matches!(e, egui::Event::Copy))
                {
                    stop = true;
                }
                if i.consume_key(egui::Modifiers::CTRL, egui::Key::D) {
                    end_input = true;
                }
            }
        });
    }
    egui::Panel::bottom("shell-input").frame(egui::Frame::new().fill(PANEL).inner_margin(Margin::symmetric(10, 8))).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Clear").on_hover_text("Empty this window (nothing is kept anywhere)").clicked() {
                    handle.shared.lock().unwrap().shell.clear();
                }
                if ui.button("Copy all").clicked() {
                    ctx.copy_text(handle.shared.lock().unwrap().shell.text());
                }
                // Windows: PowerShell or cmd for the next commands.
                if windows {
                    let mut ps = powershell;
                    let changed = ui
                        .add_enabled_ui(!running, |ui| {
                            let a = ui.selectable_value(&mut ps, false, "cmd").on_hover_text("Run the commands with cmd.exe");
                            let b = ui.selectable_value(&mut ps, true, "PowerShell").on_hover_text("Run the commands with Windows PowerShell");
                            a.changed() || b.changed()
                        })
                        .inner;
                    if changed {
                        handle.shared.lock().unwrap().shell.powershell = ps;
                        view.focus = true;
                    }
                }
                if running
                    && ui
                        .add(egui::Button::new(RichText::new("Stop").color(Color32::from_rgb(40, 8, 8))).fill(DANGER))
                        .on_hover_text("End the command and everything it started (Ctrl+C on an empty line)")
                        .clicked()
                {
                    stop = true;
                }
                if running {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let label = if running { "input ›".to_string() } else if cwd_known { prompt.clone() } else { "...".into() };
                    ui.label(RichText::new(label).font(mono.clone()).color(if running { AMBER } else { ACCENT }));
                    let hint = if running { "Type input for the command, Enter sends it · Ctrl+D ends input" } else { "Type a command, Enter runs it · Up/Down: earlier commands" };
                    let edit = egui::TextEdit::singleline(&mut view.input)
                        .id(input_id)
                        .font(mono.clone())
                        .hint_text(hint)
                        .desired_width(f32::INFINITY);
                    let enabled = live && cwd_known;
                    let resp = ui.add_enabled(enabled, edit);
                    // Read once: refocusing below makes `lost_focus()` false again.
                    let entered = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    // A disabled line can't take focus: keep the wish (e.g. the
                    // window just opened) until the helper has answered.
                    if (enabled && std::mem::take(&mut view.focus)) || entered {
                        resp.request_focus();
                    }
                    if entered {
                        view.scroll_end = true;
                        if running {
                            let text = format!("{}\n", std::mem::take(&mut view.input));
                            handle.shell_input(&text);
                        } else if let Some(cmd) = view.submit() {
                            match crate::net::needs_terminal(&cmd).filter(|_| !windows) {
                                Some(why) => handle.shell_not_run(&cmd, &why),
                                None => handle.shell_run(&cmd),
                            }
                        }
                    }
                });
            });
        });
    });
    if stop {
        handle.shell_stop();
    }
    if end_input {
        handle.shell_input("");
    }
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(10, 8)),
        )
        .show(ui, |ui| {
            if silent {
                ui.label(
                    RichText::new(
                        "The Farlink host on this computer does not answer: update it to use the shell.",
                    )
                    .color(AMBER),
                );
            } else if !live || !cwd_known {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(RichText::new("Connecting...").color(MUTED));
                });
            }
            let mut job = egui::text::LayoutJob::default();
            for (kind, text) in &parts {
                let color = match kind {
                    ShellText::Command => ACCENT,
                    ShellText::Out => TEXT,
                    ShellText::Err => DANGER,
                    ShellText::Note => AMBER,
                };
                job.append(text, 0.0, egui::TextFormat::simple(mono.clone(), color));
            }
            job.wrap.max_width = ui.available_width();
            // Follows new output while at the bottom; Enter always goes there.
            let scroll_end = std::mem::take(&mut view.scroll_end);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(job).selectable(true));
                    if scroll_end {
                        ui.scroll_to_cursor(Some(Align::BOTTOM));
                    }
                });
        });
}

/// Two-pane file browser: this computer on the left, the remote one on the right.
pub struct FilesView {
    /// "" = starting places (drives / home).
    local_dir: String,
    local: crate::net::RemoteDir,
    local_sel: Option<crate::proto::FsEntry>,
    remote_sel: Option<crate::proto::FsEntry>,
    new_folder: String,
    local_hidden: bool,
    remote_hidden: bool,
    remote_start: RemoteStart,
}

/// Where the remote side of the file browser begins: the folder remembered
/// for that computer, or (if it is gone, or nothing is remembered) its
/// primary disk, found in the list of its drives.
#[derive(Debug, Clone, PartialEq)]
enum RemoteStart {
    /// Asked for the remembered folder; waiting to see if it still exists.
    Remembered(String),
    /// Asked for the drives; waiting to pick the primary one.
    Drives,
    /// Started: where the person goes from here is remembered.
    Done,
}

/// The folder on this computer the file browser starts in: the remembered
/// one if it still exists, else the home folder, else the root.
fn local_start(remembered: Option<&str>) -> String {
    let is_dir = |p: &str| !p.is_empty() && std::path::Path::new(p).is_dir();
    if let Some(p) = remembered.filter(|p| is_dir(p)) {
        return p.to_string();
    }
    if let Some(h) = dirs::home_dir()
        .map(|h| h.display().to_string())
        .filter(|h| is_dir(h))
    {
        return h;
    }
    // "" lists the drives on Windows; elsewhere there is one root.
    if cfg!(windows) {
        String::new()
    } else {
        "/".to_string()
    }
}

/// The primary disk among a computer's starting places: `C:` on Windows
/// (else its first drive), `/` elsewhere.
fn primary_disk(roots: &[crate::proto::FsEntry]) -> Option<String> {
    let drive =
        |p: &str| p.len() >= 2 && p.as_bytes()[1] == b':' && p.as_bytes()[0].is_ascii_alphabetic();
    roots
        .iter()
        .find(|e| e.path.to_ascii_uppercase().starts_with("C:"))
        .or_else(|| roots.iter().find(|e| drive(&e.path)))
        .or_else(|| roots.iter().find(|e| e.path == "/"))
        .or(roots.first())
        .map(|e| e.path.clone())
}

impl FilesView {
    /// `local` / `remote`: what is remembered about this computer's side
    /// and about the remote computer's.
    fn new(local: &FilesSide, remote: &FilesSide) -> FilesView {
        let mut v = FilesView {
            local_dir: local_start(Some(local.dir.as_str())),
            local: Default::default(),
            local_sel: None,
            remote_sel: None,
            new_folder: String::new(),
            local_hidden: local.show_hidden,
            remote_hidden: remote.show_hidden,
            remote_start: if remote.dir.is_empty() {
                RemoteStart::Drives
            } else {
                RemoteStart::Remembered(remote.dir.clone())
            },
        };
        v.reload_local();
        v
    }

    /// The first thing to ask the remote computer for.
    fn first_remote_path(&self) -> &str {
        match &self.remote_start {
            RemoteStart::Remembered(p) => p,
            _ => "",
        }
    }

    /// Follow the start-up steps as listings arrive. Returns a folder to ask for next.
    fn remote_start_step(&mut self, remote: &crate::net::RemoteDir) -> Option<String> {
        if remote.loading {
            return None;
        }
        match &self.remote_start {
            RemoteStart::Remembered(p) if remote.path == *p => {
                if remote.error.is_some() {
                    // The remembered folder is gone: the primary disk instead.
                    self.remote_start = RemoteStart::Drives;
                    Some(String::new())
                } else {
                    self.remote_start = RemoteStart::Done;
                    None
                }
            }
            RemoteStart::Drives if remote.path.is_empty() => {
                self.remote_start = RemoteStart::Done;
                primary_disk(&remote.entries)
            }
            _ => None,
        }
    }

    fn reload_local(&mut self) {
        if let SessionMsg::FsListing {
            path,
            parent,
            entries,
            error,
            ..
        } = crate::files::listing(0, &self.local_dir)
        {
            self.local = crate::net::RemoteDir {
                path,
                parent,
                entries,
                error,
                loading: false,
            };
        }
        self.local_sel = None;
    }
}

/// "1.4 MB" style sizes.
pub fn format_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

enum PaneAction {
    Open(String),
    Select(crate::proto::FsEntry),
}

/// One side of the file browser. Returns what the person clicked.
fn file_pane(
    ui: &mut egui::Ui,
    id: &str,
    title: &str,
    dir: &crate::net::RemoteDir,
    sel: Option<&crate::proto::FsEntry>,
    show_hidden: bool,
    bar: impl FnOnce(&mut egui::Ui),
) -> Option<PaneAction> {
    let mut action = None;
    ui.label(RichText::new(title).strong().size(15.0));
    ui.horizontal(|ui| {
        if ui
            .add_enabled(dir.parent.is_some(), egui::Button::new("Up"))
            .clicked()
        {
            action = Some(PaneAction::Open(dir.parent.clone().unwrap_or_default()));
        }
        // Refresh at the right border (a spinner there while loading); the path
        // fills the space between and is cut short when it does not fit.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let btn = ui
                .add(egui::Button::new("").min_size(Vec2::splat(24.0)))
                .on_hover_text("Refresh this folder");
            let icon = Rect::from_center_size(btn.rect.center(), Vec2::splat(14.0));
            if dir.loading {
                egui::Spinner::new().paint_at(ui, icon);
            } else {
                paint_refresh(ui.painter(), icon, if btn.hovered() { TEXT } else { MUTED });
            }
            if btn.clicked() {
                action = Some(PaneAction::Open(dir.path.clone()));
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                // Clicking the path turns it into a text box (all selected): type or
                // paste a folder and press Enter to go there, Esc or click away to cancel.
                let edit_id = ui.make_persistent_id((id, "path-edit"));
                let te_id = edit_id.with("box");
                let editing: Option<(String, bool)> = ui.data(|d| d.get_temp(edit_id));
                if let Some((mut text, fresh)) = editing {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut text)
                            .id(te_id)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY),
                    );
                    if fresh {
                        r.request_focus();
                        if let Some(mut st) = egui::text_edit::TextEditState::load(ui.ctx(), te_id)
                        {
                            st.cursor.set_char_range(Some(
                                egui::text::CCursorRange::select_all_str(&text),
                            ));
                            st.store(ui.ctx(), te_id);
                        }
                    }
                    if r.lost_focus() || (!fresh && !r.has_focus()) {
                        if ui.input(|i| i.key_pressed(egui::Key::Enter)) && !text.trim().is_empty()
                        {
                            action = Some(PaneAction::Open(text.trim().to_string()));
                        }
                        ui.data_mut(|d| d.remove::<(String, bool)>(edit_id));
                    } else {
                        ui.data_mut(|d| d.insert_temp(edit_id, (text, false)));
                    }
                } else {
                    let shown = if dir.path.is_empty() {
                        "Starting places".to_string()
                    } else {
                        dir.path.clone()
                    };
                    // The whole space up to the refresh icon is clickable. A path too
                    // long for it keeps its end (the folder you are in): "…/b/c".
                    let size = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
                    let (rect, r) = ui.allocate_exact_size(size, egui::Sense::click());
                    let font = egui::TextStyle::Monospace.resolve(ui.style());
                    let width = |t: &str| {
                        ui.painter()
                            .layout_no_wrap(t.to_string(), font.clone(), MUTED)
                            .size()
                            .x
                    };
                    let fitted = tail_that_fits(&shown, rect.width() - 4.0, width);
                    let galley = ui
                        .painter()
                        .layout_no_wrap(fitted.clone(), font.clone(), MUTED);
                    let at = Pos2::new(rect.left() + 2.0, rect.center().y - galley.size().y / 2.0);
                    ui.painter_at(rect).galley(at, galley, MUTED);
                    let hint = if fitted == shown {
                        "Click to type or copy a path".to_string()
                    } else {
                        format!("{shown}\nClick to type or copy a path")
                    };
                    let r = r
                        .on_hover_cursor(egui::CursorIcon::Text)
                        .on_hover_text(hint);
                    if r.clicked() {
                        ui.data_mut(|d| d.insert_temp(edit_id, (dir.path.clone(), true)));
                    }
                }
            });
        });
    });
    if let Some(e) = &dir.error {
        ui.label(RichText::new(e).color(DANGER));
    }
    // Upload/Download and the other actions for this side, right above the list.
    ui.add_space(2.0);
    bar(ui);
    ui.add_space(2.0);
    egui::Frame::new()
        .fill(BG)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(4))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(id)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for e in dir
                        .entries
                        .iter()
                        .filter(|e| show_hidden || !e.name.starts_with('.'))
                    {
                        let selected = sel.is_some_and(|s| s.path == e.path);
                        // Room at the left for the folder icon (files line up with folder names).
                        const PAD: &str = "     ";
                        let text = if e.is_dir {
                            format!("{PAD}{}", e.name)
                        } else {
                            format!("{PAD}{}    {}", e.name, format_size(e.size))
                        };
                        let resp = ui.add(
                            egui::Button::selectable(selected, RichText::new(text).color(TEXT))
                                .min_size(Vec2::new(ui.available_width(), 20.0)),
                        );
                        if e.is_dir {
                            paint_folder(
                                ui.painter(),
                                Pos2::new(resp.rect.left() + 6.0, resp.rect.center().y),
                            );
                        }
                        if resp.double_clicked() && e.is_dir {
                            action = Some(PaneAction::Open(e.path.clone()));
                        } else if resp.clicked() {
                            action = Some(PaneAction::Select(e.clone()));
                        }
                    }
                    if dir.entries.is_empty() && dir.error.is_none() && !dir.loading {
                        ui.label(RichText::new("(empty folder)").color(MUTED));
                    }
                });
        });
    action
}

/// A small yellow folder; `at` is the middle of its left edge.
fn paint_folder(p: &egui::Painter, at: Pos2) {
    let back = Color32::from_rgb(214, 158, 46);
    let front = Color32::from_rgb(246, 196, 83);
    // The tab at the top left, then the body in front of it.
    p.rect_filled(
        Rect::from_min_size(at + Vec2::new(0.0, -6.5), Vec2::new(7.0, 4.0)),
        CornerRadius::same(1),
        back,
    );
    p.rect_filled(
        Rect::from_min_size(at + Vec2::new(0.0, -4.5), Vec2::new(16.0, 11.0)),
        CornerRadius::same(2),
        back,
    );
    p.rect_filled(
        Rect::from_min_size(at + Vec2::new(0.0, -2.5), Vec2::new(16.0, 9.0)),
        CornerRadius::same(2),
        front,
    );
}

/// `text`, or as much of its end as fits in `max` (measured by `width`),
/// starting with "…".
fn tail_that_fits(text: &str, max: f32, width: impl Fn(&str) -> f32) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    // Fewest characters dropped from the front that make it fit (binary search).
    let (mut lo, mut hi) = (1, starts.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if width(&format!("…{}", &text[starts[mid]..])) <= max {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    if hi >= starts.len() {
        "…".to_string()
    } else {
        format!("…{}", &text[starts[hi]..])
    }
}

/// A short arrow centred on `c`, pointing right (`dir` 1.0) or left (-1.0).
fn paint_arrow(p: &egui::Painter, c: Pos2, dir: f32, color: Color32) {
    let stroke = Stroke::new(1.8, color);
    p.line_segment(
        [c - Vec2::new(6.0 * dir, 0.0), c + Vec2::new(4.0 * dir, 0.0)],
        stroke,
    );
    let tip = c + Vec2::new(7.0 * dir, 0.0);
    p.add(egui::Shape::convex_polygon(
        vec![
            tip,
            tip - Vec2::new(5.5 * dir, 4.5),
            tip - Vec2::new(5.5 * dir, -4.5),
        ],
        color,
        Stroke::NONE,
    ));
}

/// An × filling `r` (the clear-search icon).
fn paint_cross(p: &egui::Painter, r: Rect, color: Color32) {
    let s = Stroke::new(1.6, color);
    p.line_segment([r.left_top(), r.right_bottom()], s);
    p.line_segment([r.right_top(), r.left_bottom()], s);
}

/// The power symbol (open circle with a bar through its gap) inside `r`.
fn paint_power(p: &egui::Painter, r: Rect, color: Color32) {
    let c = r.center();
    let rad = r.width() * 0.4;
    let stroke = Stroke::new(1.8, color);
    // Circle open at the top: from about 1 o'clock round to 11 o'clock, clockwise.
    let gap = 0.28 * std::f32::consts::PI;
    let (a0, a1) = (
        -0.5 * std::f32::consts::PI + gap,
        1.5 * std::f32::consts::PI - gap,
    );
    let pts: Vec<Pos2> = (0..=32)
        .map(|i| {
            let a = a0 + (a1 - a0) * i as f32 / 32.0;
            c + rad * Vec2::new(a.cos(), a.sin())
        })
        .collect();
    p.add(egui::Shape::line(pts, stroke));
    p.line_segment(
        [
            c - Vec2::new(0.0, rad * 1.15),
            c - Vec2::new(0.0, rad * 0.15),
        ],
        stroke,
    );
}

/// A circular arrow (the refresh icon) inside `r`.
fn paint_refresh(p: &egui::Painter, r: Rect, color: Color32) {
    let c = r.center();
    let rad = r.width() * 0.4;
    // Open circle from about 2 o'clock round to 10 o'clock, clockwise.
    let (a0, a1) = (-0.15 * std::f32::consts::PI, 1.35 * std::f32::consts::PI);
    let at = |a: f32| c + rad * Vec2::new(a.cos(), a.sin());
    let pts: Vec<Pos2> = (0..=24)
        .map(|i| at(a0 + (a1 - a0) * i as f32 / 24.0))
        .collect();
    p.add(egui::Shape::line(pts, Stroke::new(1.6, color)));
    // Arrow head at the start, pointing back along the circle (anticlockwise tangent).
    let tip = at(a0);
    let back = Vec2::new(a0.sin(), -a0.cos()); // direction the head points
    let side = Vec2::new(-back.y, back.x);
    let s = rad * 1.1;
    p.add(egui::Shape::convex_polygon(
        vec![
            tip + back * s * 0.55,
            tip - back * s * 0.2 + side * s * 0.5,
            tip - back * s * 0.2 - side * s * 0.5,
        ],
        color,
        Stroke::NONE,
    ));
}

/// Contents of the file browser window. Returns true when it should close.
fn files_window(ui: &mut egui::Ui, s: &mut OpenSession) -> bool {
    let ctx = ui.ctx().clone();
    if ctx.input(|i| i.viewport().close_requested()) {
        return true;
    }
    let Some(fv) = s.files.as_mut() else {
        return true;
    };
    let (remote, transfers) = {
        let mut sh = s.handle.shared.lock().unwrap();
        if sh.remote_changed {
            sh.remote_changed = false;
            let p = sh.remote_dir.path.clone();
            drop(sh);
            s.handle.list_remote(&p);
            sh = s.handle.shared.lock().unwrap();
        }
        (sh.remote_dir.clone(), sh.transfers.clone())
    };
    if let Some(next) = fv.remote_start_step(&remote) {
        s.handle.list_remote(&next);
    }
    // Transfers bar only once something has been copied.
    if !transfers.is_empty() {
        egui::Panel::bottom("transfers")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                for t in transfers.iter().rev().take(5) {
                    ui.horizontal(|ui| {
                        ui.label(if t.upload { "Upload" } else { "Download" });
                        ui.label(RichText::new(&t.name).strong());
                        let got = t.progress();
                        let frac = if t.total == 0 {
                            1.0
                        } else {
                            got as f32 / t.total as f32
                        };
                        match &t.state {
                            TransferState::Running => {
                                ui.add(egui::ProgressBar::new(frac).desired_width(200.0).text(
                                    format!("{} of {}", format_size(got), format_size(t.total)),
                                ));
                            }
                            TransferState::Done => {
                                ui.label(
                                    RichText::new(format!("done · {}", format_size(t.total)))
                                        .color(OK),
                                );
                            }
                            TransferState::Failed(e) => {
                                ui.label(RichText::new(format!("failed: {e}")).color(DANGER));
                            }
                        }
                    });
                }
            });
    }
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(12)))
        .show(ui, |ui| {
            ui.columns(2, |cols| {
                let local_hidden = fv.local_hidden;
                let local_bar = |ui: &mut egui::Ui| {
                    ui.horizontal(|ui| {
                        let up_ok = fv.local_sel.as_ref().is_some_and(|e| !e.is_dir)
                            && !remote.path.is_empty();
                        let r = ui
                            .add_enabled(
                                up_ok,
                                egui::Button::new(RichText::new("Upload      ").strong()),
                            )
                            .on_hover_text("Copy the selected file to the remote folder");
                        paint_arrow(
                            ui.painter(),
                            Pos2::new(r.rect.right() - 17.0, r.rect.center().y),
                            1.0,
                            if up_ok { TEXT } else { MUTED },
                        );
                        if r.clicked()
                            && let Some(e) = &fv.local_sel
                        {
                            s.handle.upload(PathBuf::from(&e.path), remote.path.clone());
                        }
                        ui.checkbox(&mut fv.local_hidden, "Show hidden files");
                    });
                };
                if let Some(a) = file_pane(
                    &mut cols[0],
                    "local",
                    "This computer",
                    &fv.local,
                    fv.local_sel.as_ref(),
                    local_hidden,
                    local_bar,
                ) {
                    match a {
                        PaneAction::Open(p) => {
                            fv.local_dir = p;
                            fv.reload_local();
                        }
                        PaneAction::Select(e) => fv.local_sel = Some(e),
                    }
                }
                let title = format!("Remote: {}", s.name);
                // Right-aligned, so laid out from the right: Download first, the name box last.
                let remote_hidden = fv.remote_hidden;
                let remote_bar = |ui: &mut egui::Ui| {
                    let row = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
                    ui.allocate_ui_with_layout(
                        row,
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            let down_ok = fv.remote_sel.as_ref().is_some_and(|e| !e.is_dir)
                                && !fv.local_dir.is_empty();
                            let r = ui
                                .add_enabled(
                                    down_ok,
                                    egui::Button::new(RichText::new("      Download").strong()),
                                )
                                .on_hover_text("Copy the selected remote file here");
                            paint_arrow(
                                ui.painter(),
                                Pos2::new(r.rect.left() + 17.0, r.rect.center().y),
                                -1.0,
                                if down_ok { TEXT } else { MUTED },
                            );
                            if r.clicked()
                                && let Some(e) = &fv.remote_sel
                            {
                                s.handle.download(e, PathBuf::from(&fv.local_dir));
                            }
                            ui.checkbox(&mut fv.remote_hidden, "Show hidden files");
                            let name_ok = crate::files::safe_name(&fv.new_folder).is_some()
                                && !remote.path.is_empty();
                            if ui
                                .add_enabled(name_ok, egui::Button::new("Create folder"))
                                .clicked()
                            {
                                let p = PathBuf::from(&remote.path).join(fv.new_folder.trim());
                                s.handle.mkdir_remote(&p.display().to_string());
                                fv.new_folder.clear();
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut fv.new_folder)
                                    .hint_text("New folder name")
                                    .desired_width(180.0),
                            );
                        },
                    );
                };
                if let Some(a) = file_pane(
                    &mut cols[1],
                    "remote",
                    &title,
                    &remote,
                    fv.remote_sel.as_ref(),
                    remote_hidden,
                    remote_bar,
                ) {
                    match a {
                        PaneAction::Open(p) => {
                            fv.remote_sel = None;
                            s.handle.list_remote(&p);
                        }
                        PaneAction::Select(e) => fv.remote_sel = Some(e),
                    }
                }
            });
        });
    // Downloads land in the left folder: show them as they finish.
    if transfers.iter().any(|t| {
        !t.upload
            && t.state == TransferState::Done
            && t.local
                .parent()
                .is_some_and(|p| p.display().to_string() == fv.local_dir)
    }) && !fv.local.entries.iter().any(|e| {
        transfers
            .iter()
            .any(|t| !t.upload && t.local.display().to_string() == e.path)
    }) {
        fv.reload_local();
    }
    false
}

impl OpenSession {
    /// Give the keyboard back to the local desktop; the remote Windows key
    /// is let go if it was down.
    fn release_hold(&mut self) {
        if let Some((_, hold)) = self.hold.take() {
            // Windows: the hook itself sends the release when dropped.
            let own_meta = hold.meta_down().is_none();
            drop(hold);
            if own_meta && self.meta {
                self.handle.send(SessionMsg::Input {
                    event: InputEvent::Key {
                        key: "Meta".into(),
                        down: false,
                    },
                });
            }
            self.meta = false;
        }
        self.hold_unfocused = None;
    }

    /// A connection just started, with what the settings remember for `machine_id`.
    fn new(
        id: u64,
        handle: SessionHandle,
        machine_id: Option<String>,
        name: String,
        quality: Quality,
        cfg: &ViewerConfig,
    ) -> OpenSession {
        let remembered_remote = machine_id
            .as_ref()
            .and_then(|id| cfg.files_remote.get(id).cloned())
            .unwrap_or_default();
        let controls_hidden = machine_id
            .as_deref()
            .is_some_and(|id| cfg.controls_hidden(id));
        OpenSession {
            id,
            handle,
            key: machine_id.clone(),
            machine_id: machine_id.clone(),
            name,
            quality,
            textures: HashMap::new(),
            builders: HashMap::new(),
            mods: egui::Modifiers::default(),
            scroll_acc: Vec2::ZERO,
            max_before_fullscreen: HashSet::new(),
            minimized: HashSet::new(),
            raise: false,
            scale: cfg.scale_mode,
            scale_changed: false,
            quality_changed: false,
            applied_scale: HashMap::new(),
            controls_hidden,
            // A machine id is the key itself; a temporary link's comes once live.
            controls_loaded: machine_id.is_some(),
            controls_changed: false,
            reveal: HashMap::new(),
            alt_grab: None,
            hold: None,
            hold_seen: false,
            hold_unfocused: None,
            hold_failed: None,
            meta: false,
            last_watch: None,
            files: None,
            mute_toggled: false,
            focused: HashSet::new(),
            mouse_used: None,
            pointer_textures: HashMap::new(),
            remote_pointer: None,
            files_only: false,
            files_local: cfg.files_local.clone(),
            files_remote: remembered_remote,
            shell: None,
            recordings: HashMap::new(),
            record_toggle: false,
            can_record: false,
        }
    }

    /// Hide or show the controls the way they were last left for this
    /// computer, once its key is known (a temporary link's only once live).
    fn load_controls(&mut self, cfg: &ViewerConfig) {
        if !self.controls_loaded
            && let Some(key) = &self.key
        {
            self.controls_loaded = true;
            self.controls_hidden = cfg.controls_hidden(key);
        }
    }

    /// "Rec" / "Stop rec": while any screen is recorded every recording
    /// stops, else every screen in `monitors` starts recording, each into
    /// its own file. What to tell the user, one line per screen.
    fn toggle_recording(&mut self, monitors: &[MonitorInfo]) -> Vec<String> {
        if !self.recordings.is_empty() {
            return self.stop_recordings();
        }
        let mut said = Vec::new();
        for mon in monitors {
            let path = new_temp_file(&self.name, &mon.label(), "mp4");
            match crate::record::Recording::start(&path) {
                Ok(rec) => {
                    self.recordings
                        .insert(mon.index, ScreenRecording { rec, seen: None });
                    said.push(format!("Recording {} to {}", mon.label(), path.display()));
                }
                Err(e) => said.push(format!("Can't record {}: {e:#}", mon.label())),
            }
        }
        said
    }

    /// Stop every recording of this connection (it is closing): what was saved.
    fn stop_recordings(&mut self) -> Vec<String> {
        let mut screens: Vec<u8> = self.recordings.keys().copied().collect();
        screens.sort();
        screens
            .into_iter()
            .filter_map(|i| self.recordings.remove(&i))
            .map(|r| recording_saved(r.rec.stop()))
            .collect()
    }

    /// Hand the recordings the screens as they look now (with the pointer
    /// drawn in) when they changed. Returns when to look again for a change
    /// that came too soon after the last picture, and the messages of
    /// recordings that failed (they are stopped).
    fn record_step(&mut self, monitors: &[MonitorInfo]) -> (Option<Duration>, Vec<String>) {
        if self.recordings.is_empty() {
            return (None, Vec::new());
        }
        let mut failed: Vec<u8> = Vec::new();
        let now = Instant::now();
        let mut wait: Option<Duration> = None;
        {
            let sh = self.handle.shared.lock().unwrap();
            for (index, r) in &mut self.recordings {
                if r.rec.failed().is_some() {
                    failed.push(*index);
                    continue;
                }
                let Some(frame) = sh.canvases.get(index).and_then(|c| c.frame.as_ref()) else {
                    continue;
                };
                let seen = (sh.canvases[index].generation, sh.pointer);
                if r.seen == Some(seen) {
                    continue;
                }
                let due = r.rec.due(now);
                if !due.is_zero() {
                    wait = Some(wait.map_or(due, |w| w.min(due)));
                    continue;
                }
                let mut picture = frame.clone();
                if let Some((x, y, shape)) = sh.pointer
                    && let Some(mon) = monitors.iter().find(|m| m.index == *index)
                    && let Some(img) = sh.pointer_shapes.get(&shape)
                {
                    // The picture may be smaller than the screen (picture size setting).
                    let px = (x - mon.x) as i64 * picture.width as i64 / mon.width.max(1) as i64;
                    let py = (y - mon.y) as i64 * picture.height as i64 / mon.height.max(1) as i64;
                    crate::record::draw_pointer(&mut picture, img, px as i32, py as i32);
                }
                r.rec.push(picture, now);
                r.seen = Some(seen);
            }
        }
        let messages = failed
            .into_iter()
            .filter_map(|i| self.recordings.remove(&i))
            .map(|r| {
                let why = r.rec.failed().unwrap_or_default();
                let path = r.rec.path().display().to_string();
                drop(r);
                format!("Recording stopped ({why}): {path}")
            })
            .collect();
        (wait, messages)
    }

    fn open_files(&mut self) {
        if self.files.is_none() {
            let fv = FilesView::new(&self.files_local, &self.files_remote);
            self.handle.list_remote(fv.first_remote_path());
            self.files = Some(fv);
        }
    }

    /// Take note of where the open file browser is now and what it shows.
    /// Returns (this computer's side changed, the remote side changed).
    fn note_files(&mut self) -> (bool, bool) {
        let Some(fv) = self.files.as_ref() else {
            return (false, false);
        };
        let mut local = FilesSide {
            dir: self.files_local.dir.clone(),
            show_hidden: fv.local_hidden,
        };
        if !fv.local_dir.is_empty() {
            local.dir.clone_from(&fv.local_dir);
        }
        let mut remote = FilesSide {
            dir: self.files_remote.dir.clone(),
            show_hidden: fv.remote_hidden,
        };
        {
            // The remote folder counts once the start-up steps are over and it could be read.
            let sh = self.handle.shared.lock().unwrap();
            let r = &sh.remote_dir;
            if fv.remote_start == RemoteStart::Done
                && !r.loading
                && r.error.is_none()
                && !r.path.is_empty()
            {
                remote.dir.clone_from(&r.path);
            }
        }
        let changed = (local != self.files_local, remote != self.files_remote);
        self.files_local = local;
        self.files_remote = remote;
        changed
    }
}

impl OpenSession {
    fn update_textures(&mut self, ctx: &egui::Context) {
        let mut shared = self.handle.shared.lock().unwrap();
        let mut drawn = Vec::new();
        for (mon, canvas) in shared.canvases.iter_mut() {
            let current = self.textures.get(mon).map(|t| t.1);
            if canvas.frame.is_none() || current == Some(canvas.generation) {
                continue;
            }
            drawn.push(*mon);
            let dirty = canvas.take_dirty();
            let Some(frame) = &canvas.frame else { continue };
            let size = [frame.width as usize, frame.height as usize];
            match self.textures.get_mut(mon) {
                // Same size: upload only the parts that changed.
                Some((tex, generation)) if tex.size() == size => {
                    for r in dirty {
                        if r.w == 0 || r.h == 0 {
                            continue;
                        }
                        let part = frame.crop(r);
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [r.w as usize, r.h as usize],
                            &part.rgba,
                        );
                        tex.set_partial(
                            [r.x as usize, r.y as usize],
                            img,
                            egui::TextureOptions::LINEAR,
                        );
                    }
                    *generation = canvas.generation;
                }
                Some((tex, generation)) => {
                    tex.set(
                        egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba),
                        egui::TextureOptions::LINEAR,
                    );
                    *generation = canvas.generation;
                }
                None => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba);
                    let tex = ctx.load_texture(
                        format!("s{}m{}", self.id, mon),
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.textures.insert(*mon, (tex, canvas.generation));
                }
            }
        }
        for mon in drawn {
            shared.drawn(mon);
        }
        for (id, img) in &shared.pointer_shapes {
            if !self.pointer_textures.contains_key(id) {
                let pic = egui::ColorImage::from_rgba_unmultiplied(
                    [img.width as usize, img.height as usize],
                    &img.rgba,
                );
                let tex = ctx.load_texture(
                    format!("s{}p{}", self.id, id),
                    pic,
                    egui::TextureOptions::LINEAR,
                );
                self.pointer_textures
                    .insert(*id, (tex, [img.width, img.height, img.hot_x, img.hot_y]));
            }
        }
        self.remote_pointer = shared.pointer;
        if self.key.is_none() && shared.state == ConnState::Live {
            self.key = Some(match &self.machine_id {
                Some(id) => id.clone(),
                None => format!("host:{}", shared.hostname),
            });
        }
    }
}

// ------------------------------------------------------------------ input mapping

/// Remote key name for an egui key, and whether it normally produces text.
pub fn remote_key(key: egui::Key) -> Option<(&'static str, bool)> {
    use egui::Key as K;
    let name = match key {
        K::ArrowUp => "ArrowUp",
        K::ArrowDown => "ArrowDown",
        K::ArrowLeft => "ArrowLeft",
        K::ArrowRight => "ArrowRight",
        // The Windows key.
        K::SuperLeft | K::SuperRight => "Meta",
        other => other.name(),
    };
    crate::keys::keysym(name)?;
    let texty = name.len() == 1
        || matches!(
            name,
            "Space"
                | "Minus"
                | "Equals"
                | "OpenBracket"
                | "CloseBracket"
                | "Backslash"
                | "Semicolon"
                | "Quote"
                | "Comma"
                | "Period"
                | "Slash"
                | "Backtick"
        );
    Some((name, texty))
}

/// Turn this frame's egui events into remote input for monitor `mon` shown
/// in `rect`, of which only `visible` is on screen (scrolled picture).
/// `keyboard` is false when the window isn't focused.
pub fn map_events(
    events: &[egui::Event],
    rect: Rect,
    visible: Rect,
    mon: u8,
    prev_mods: &mut egui::Modifiers,
    meta: &mut bool,
    mods: egui::Modifiers,
    keyboard: bool,
) -> Vec<InputEvent> {
    let norm = |p: Pos2| {
        (
            (p.x - rect.min.x) / rect.width(),
            (p.y - rect.min.y) / rect.height(),
        )
    };
    let hit = |p: Pos2| rect.contains(p) && visible.contains(p);
    let mut out = Vec::new();
    if keyboard {
        for (was, now, name) in [
            (prev_mods.ctrl, mods.ctrl, "Control"),
            (prev_mods.shift, mods.shift, "Shift"),
            (prev_mods.alt, mods.alt, "Alt"),
        ] {
            if was != now {
                out.push(InputEvent::Key {
                    key: name.into(),
                    down: now,
                });
            }
        }
        *prev_mods = mods;
    }
    let mut last_move = None;
    for ev in events {
        match ev {
            egui::Event::PointerMoved(p) if hit(*p) => {
                let (x, y) = norm(*p);
                last_move = Some(InputEvent::MouseMove { mon, x, y });
            }
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            } => {
                if *pressed && !hit(*pos) {
                    continue;
                }
                // Ctrl+Shift+click: show the remote person this spot instead of clicking.
                if *button == egui::PointerButton::Primary
                    && modifiers.ctrl
                    && modifiers.shift
                    && !modifiers.alt
                {
                    if *pressed {
                        if let Some(m) = last_move.take() {
                            out.push(m);
                        }
                        let (x, y) = norm(*pos);
                        out.push(InputEvent::Ping {
                            mon,
                            x: x.clamp(0.0, 1.0),
                            y: y.clamp(0.0, 1.0),
                        });
                    }
                    continue;
                }
                let button = match button {
                    egui::PointerButton::Primary => MouseButton::Left,
                    egui::PointerButton::Secondary => MouseButton::Right,
                    egui::PointerButton::Middle => MouseButton::Middle,
                    _ => continue,
                };
                if let Some(m) = last_move.take() {
                    out.push(m);
                }
                let (x, y) = norm(*pos);
                out.push(InputEvent::MouseButton {
                    mon,
                    x: x.clamp(0.0, 1.0),
                    y: y.clamp(0.0, 1.0),
                    button,
                    down: *pressed,
                });
            }
            egui::Event::MouseWheel { unit, delta, .. } => {
                let s = match unit {
                    egui::MouseWheelUnit::Line => *delta,
                    egui::MouseWheelUnit::Point => *delta / 40.0,
                    egui::MouseWheelUnit::Page => *delta * 10.0,
                };
                out.push(InputEvent::Scroll { dx: s.x, dy: s.y });
            }
            egui::Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } if keyboard => {
                if let Some((name, texty)) = remote_key(*key) {
                    if name == "Meta" {
                        if *meta == *pressed {
                            continue; // key repeat, or already sent by the hook
                        }
                        *meta = *pressed;
                    }
                    // With the Windows key down letters are shortcuts (Win+R, Win+E…): keys, not text.
                    if !texty || modifiers.ctrl || modifiers.alt || *meta {
                        out.push(InputEvent::Key {
                            key: name.into(),
                            down: *pressed,
                        });
                    }
                }
            }
            egui::Event::Text(t) if keyboard && !mods.ctrl && !mods.alt && !*meta => {
                out.push(InputEvent::Text { text: t.clone() });
            }
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) if keyboard => {
                let k = match ev {
                    egui::Event::Copy => "C",
                    egui::Event::Cut => "X",
                    _ => "V",
                };
                out.push(InputEvent::Key {
                    key: k.into(),
                    down: true,
                });
                out.push(InputEvent::Key {
                    key: k.into(),
                    down: false,
                });
            }
            _ => {}
        }
    }
    if let Some(m) = last_move {
        out.insert(0, m);
    }
    out
}

/// Largest rect with the picture's aspect ratio inside `avail`, centred.
pub fn fit_rect(avail: Rect, w: f32, h: f32) -> Rect {
    let scale = (avail.width() / w).min(avail.height() / h).max(0.01);
    Rect::from_center_size(avail.center(), Vec2::new(w * scale, h * scale))
}

// ------------------------------------------------------------------ app

/// An open "Rename computer" dialog.
/// How often the selected computer's screen pictures are refreshed.
const PREVIEW_EVERY: Duration = Duration::from_secs(5);
/// How many computers' last preview pictures stay in memory.
const PREVIEW_MEMORY: usize = 64;

/// Small pictures of the selected computer's screens.
struct PreviewState {
    machine_id: String,
    /// When the last answer (or error) came; the next request is due after [`PREVIEW_EVERY`].
    fetched: Option<Instant>,
    /// Seconds since 1970 when the pictures were taken.
    taken: u64,
    textures: HashMap<u8, egui::TextureHandle>,
    /// The decoded pictures behind `textures`, for "Take screenshot".
    frames: HashMap<u8, Arc<Frame>>,
    error: Option<String>,
    /// The computer's screens: only a preview with a picture of each is remembered.
    screens: Vec<u8>,
}

type PreviewResult = (String, u64, Vec<(u8, Frame)>);

struct NotesEdit {
    machine_id: String,
    name: String,
    text: String,
    /// The text as last saved / received from the relay.
    saved: String,
}

/// The "Tags" dialog: make, rename, recolour and remove tags. `editing`
/// = the tag in the form (None = a new one).
struct TagsEdit {
    editing: Option<String>,
    name: String,
    color: &'static str,
    /// Opened from a computer's menu: a new tag is put on it too.
    for_machine: Option<String>,
    focus: bool,
    /// "Delete" was clicked once for this tag: the next click removes it.
    confirm_delete: Option<String>,
}

impl TagsEdit {
    fn new(for_machine: Option<String>) -> TagsEdit {
        TagsEdit {
            editing: None,
            name: String::new(),
            color: TAG_COLORS[6].0,
            for_machine,
            focus: true,
            confirm_delete: None,
        }
    }
}

/// A change to the administrator's tags, sent to the relay.
#[derive(Clone, Debug, PartialEq)]
enum TagOp {
    /// Replace a computer's tags.
    Set {
        machine: String,
        tags: Vec<String>,
    },
    /// A new tag, also put on `put_on` when given.
    Create {
        name: String,
        color: String,
        put_on: Option<String>,
    },
    Edit {
        id: String,
        name: String,
        color: String,
    },
    Delete {
        id: String,
    },
}

/// Shows a tag change in the list at once (the relay confirms on the next
/// refresh). A new tag gets the id `new_id`.
fn apply_tag_op(o: &mut Overview, op: &TagOp, new_id: &str) {
    match op {
        TagOp::Set { machine, tags } => {
            if let Some(m) = o.machines.iter_mut().find(|m| m.machine.id == *machine) {
                m.machine.tags = tags.clone();
            }
        }
        TagOp::Create {
            name,
            color,
            put_on,
        } => {
            o.tags.push(Tag {
                id: new_id.to_string(),
                name: name.clone(),
                color: color.clone(),
            });
            o.tags
                .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            if let Some(m) = o
                .machines
                .iter_mut()
                .find(|m| Some(&m.machine.id) == put_on.as_ref())
            {
                m.machine.tags.push(new_id.to_string());
            }
        }
        TagOp::Edit { id, name, color } => {
            if let Some(t) = o.tags.iter_mut().find(|t| t.id == *id) {
                t.name = name.clone();
                t.color = color.clone();
            }
            o.tags
                .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        }
        TagOp::Delete { id } => {
            o.tags.retain(|t| t.id != *id);
            for m in &mut o.machines {
                m.machine.tags.retain(|t| t != id);
            }
        }
    }
}

/// How a tag is picked in the filter above the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagPick {
    /// Left click: only computers with this tag.
    With,
    /// Right click: only computers without this tag.
    Without,
}

/// Whether a computer has every tag picked "with" and none picked "without".
fn matches_tags(m: &MachineView, filter: &HashMap<String, TagPick>) -> bool {
    filter
        .iter()
        .all(|(t, pick)| m.machine.tags.contains(t) == (*pick == TagPick::With))
}

/// The "In use", "Warnings" and "UPS" chips before the tags above the list:
/// left click = only computers that have it, right click = only those that
/// don't.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StateFilter {
    in_use: Option<TagPick>,
    warnings: Option<TagPick>,
    ups: Option<TagPick>,
}

impl StateFilter {
    fn matches(&self, m: &MachineView) -> bool {
        let fits =
            |pick: Option<TagPick>, has: bool| pick.is_none_or(|p| has == (p == TagPick::With));
        fits(self.in_use, in_use(m))
            && fits(self.warnings, has_warning(m))
            && fits(self.ups, has_ups(m))
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Whether the computer's row shows a yellow or red mark: a disk or UPS that
/// needs a look, or its Farlink host is out of date (or failed to update).
fn has_warning(m: &MachineView) -> bool {
    use crate::disk_health::Level;
    !m.up_to_date
        || m.update_error.is_some()
        || m.disk_health
            .as_ref()
            .is_some_and(|r| r.level >= Level::Watch)
        || m.ups.as_ref().is_some_and(|r| r.needs_look())
}

/// Whether someone is connected to the computer right now (controlling or
/// watching, through the app, a browser, a link or `farlink mcp`).
fn in_use(m: &MachineView) -> bool {
    m.sessions > 0
}

/// Who is connected to each computer, from the overview's session list
/// (administrators only: the relay leaves it empty for people).
fn sessions_by_machine(ov: &Overview) -> HashMap<String, Vec<SessionView>> {
    let mut by: HashMap<String, Vec<SessionView>> = HashMap::new();
    for s in ov
        .sessions
        .iter()
        .filter_map(|v| serde_json::from_value::<SessionView>(v.clone()).ok())
    {
        by.entry(s.machine_id.clone()).or_default().push(s);
    }
    by
}

/// Purple of an AI assistant (`farlink mcp`), as the web admin's "MCP" tag.
const MCP_COLOR: Color32 = Color32::from_rgb(185, 164, 255);

/// The small pill in a computer's row while someone is connected to it:
/// "controlled" when any connection may use mouse and keyboard, else
/// "watched"; "MCP · " first when an AI assistant is among them.
fn in_use_pill(sessions: &[SessionView]) -> Option<(String, Color32)> {
    if sessions.is_empty() {
        return None;
    }
    let what = if sessions.iter().any(|s| !s.view_only) {
        "controlled"
    } else {
        "watched"
    };
    Some(if sessions.iter().any(|s| s.mcp) {
        (format!("MCP · {what}"), MCP_COLOR)
    } else {
        (what.to_string(), ACCENT)
    })
}

/// One connection in words: "Anna controls it through MCP (AI assistant)
/// · for 12 min".
fn session_line(s: &SessionView, now: u64) -> String {
    let who = if s.who.is_empty() {
        "Someone"
    } else {
        s.who.as_str()
    };
    let verb = if s.view_only { "watches" } else { "controls" };
    let via = if s.mcp {
        " through MCP (AI assistant)"
    } else {
        ""
    };
    format!(
        "{who} {verb} it{via} · for {}",
        human_duration(now.saturating_sub(s.started))
    )
}

/// Whether a UPS is connected to the computer (its last reading named one).
fn has_ups(m: &MachineView) -> bool {
    m.ups.as_ref().is_some_and(|r| !r.units.is_empty())
}

/// [`pick_tag`] for a chip that is on or off.
fn pick_state(cur: &mut Option<TagPick>, pick: TagPick) {
    *cur = if *cur == Some(pick) { None } else { Some(pick) };
}

/// What the "Warnings" / "UPS" chip says when the pointer is on it.
fn state_hint(pick: Option<TagPick>, with: &str, without: &str) -> String {
    match pick {
        None => format!("click: only computers {with} · right-click: only computers {without}"),
        Some(TagPick::With) => format!(
            "showing only computers {with} · click: stop · right-click: only those {without} instead"
        ),
        Some(TagPick::Without) => format!(
            "showing only computers {without} · right-click: stop · click: only those {with} instead"
        ),
    }
}

/// A click on a tag in the filter: the same pick again takes it off, the
/// other one switches it.
fn pick_tag(filter: &mut HashMap<String, TagPick>, id: &str, pick: TagPick) {
    if filter.get(id) == Some(&pick) {
        filter.remove(id);
    } else {
        filter.insert(id.to_string(), pick);
    }
}

/// What a tag in the filter says when the pointer is on it.
fn tag_hint(pick: Option<TagPick>) -> &'static str {
    match pick {
        None => "click: only computers with this tag · right-click: hide computers with it",
        Some(TagPick::With) => {
            "showing only computers with this tag · click: stop · right-click: hide them instead"
        }
        Some(TagPick::Without) => {
            "hiding computers with this tag · right-click: stop · click: show only them instead"
        }
    }
}

/// The tags of a computer, in the overview's order (by name).
fn tags_of<'a>(m: &MachineSummary, tags: &'a [Tag]) -> Vec<&'a Tag> {
    tags.iter().filter(|t| m.tags.contains(&t.id)).collect()
}

fn tag_color(t: &Tag) -> Color32 {
    let [r, g, b] = tag_rgb(&t.color);
    Color32::from_rgb(r, g, b)
}

/// Text drawn on a filled tag: dark on light colours (amber), else white.
fn text_on(c: Color32) -> Color32 {
    let lum = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
    if lum > 150.0 {
        Color32::from_rgb(20, 20, 24)
    } else {
        Color32::WHITE
    }
}

/// A tag's colour made lighter, for its name on the dark list.
fn tag_text(c: Color32) -> Color32 {
    let l = |v: u8| v + ((255 - v) as f32 * 0.35) as u8;
    Color32::from_rgb(l(c.r()), l(c.g()), l(c.b()))
}

/// A tag as a clickable chip: filled when `on`.
/// A filled tag, as in the Tags dialog.
fn tag_chip(ui: &mut egui::Ui, t: &Tag) -> egui::Response {
    let c = tag_color(t);
    ui.add(
        egui::Button::new(RichText::new(&t.name).size(12.0).color(text_on(c)))
            .fill(c)
            .stroke(Stroke::new(1.0, c.gamma_multiply(0.8)))
            .corner_radius(CornerRadius::same(10))
            .min_size(Vec2::new(0.0, 22.0)),
    )
}

/// A tag in the filter above the list: picked "with" = filled + a tick,
/// picked "without" = crossed out + a no-entry sign.
fn tag_button(ui: &mut egui::Ui, t: &Tag, pick: Option<TagPick>) -> egui::Response {
    let c = tag_color(t);
    let with = pick == Some(TagPick::With);
    let colour = if with { text_on(c) } else { tag_text(c) };
    // Room for the mark on the left; only the name is crossed out.
    let mut job = egui::text::LayoutJob::default();
    let style = ui.style().clone();
    if pick.is_some() {
        RichText::new("     ").size(12.0).append_to(
            &mut job,
            &style,
            egui::FontSelection::Default,
            Align::Center,
        );
    }
    let mut name = RichText::new(&t.name).size(12.0).color(colour);
    if pick == Some(TagPick::Without) {
        name = name.strikethrough();
    }
    name.append_to(
        &mut job,
        &style,
        egui::FontSelection::Default,
        Align::Center,
    );
    let text = job;
    let r = ui.add(
        egui::Button::new(text)
            .fill(if with { c } else { c.gamma_multiply(0.18) })
            .stroke(Stroke::new(1.0, c.gamma_multiply(0.8)))
            .corner_radius(CornerRadius::same(10))
            .min_size(Vec2::new(0.0, 22.0)),
    );
    if let Some(pick) = pick {
        let p = ui.painter();
        let mid = Pos2::new(r.rect.left() + 13.0, r.rect.center().y);
        match pick {
            TagPick::With => {
                let s = Stroke::new(1.8, text_on(c));
                p.line_segment([mid + Vec2::new(-4.0, 0.0), mid + Vec2::new(-1.2, 3.0)], s);
                p.line_segment([mid + Vec2::new(-1.2, 3.0), mid + Vec2::new(4.0, -3.5)], s);
            }
            TagPick::Without => {
                let s = Stroke::new(1.6, tag_text(c));
                p.circle_stroke(mid, 4.8, s);
                let d = 4.8 * std::f32::consts::FRAC_1_SQRT_2;
                p.line_segment([mid + Vec2::new(-d, -d), mid + Vec2::new(d, d)], s);
            }
        }
    }
    r
}

/// Paints tag chips in one line from `pos`; the ones that do not fit in
/// `max_w` become "+N".
fn paint_tags(p: &egui::Painter, pos: Pos2, tags: &[&Tag], max_w: f32) {
    let font = FontId::proportional(11.0);
    let mut x = pos.x;
    for (i, t) in tags.iter().enumerate() {
        let c = tag_color(t);
        let g = p.layout_no_wrap(t.name.clone(), font.clone(), tag_text(c));
        let w = g.size().x + 12.0;
        let rest = tags.len() - i - 1;
        if x + w > pos.x + max_w - if rest > 0 { 30.0 } else { 0.0 } {
            p.text(
                Pos2::new(x, pos.y + 8.0),
                Align2::LEFT_CENTER,
                format!("+{}", tags.len() - i),
                font,
                MUTED,
            );
            return;
        }
        let r = Rect::from_min_size(Pos2::new(x, pos.y), Vec2::new(w, 16.0));
        p.rect_filled(r, CornerRadius::same(8), c.gamma_multiply(0.22));
        p.rect_stroke(
            r,
            CornerRadius::same(8),
            Stroke::new(1.0, c.gamma_multiply(0.7)),
            StrokeKind::Inside,
        );
        p.galley(
            Pos2::new(x + 6.0, r.center().y - g.size().y / 2.0),
            g,
            tag_text(c),
        );
        x += w + 5.0;
    }
}

/// What became of the last "Run self-test" (shown next to the button).
struct UpsTestNote {
    machine_id: String,
    at: Instant,
    text: String,
    ok: bool,
}

/// "Restart..." / "Shut down..." clicked: asks before anything happens.
struct PowerAsk {
    machine_id: String,
    name: String,
    action: PowerAction,
    /// Who is signed in there, if the helper said.
    user: Option<String>,
}

/// "Uninstall host..." clicked: the administrator types the computer's
/// name before anything happens (`crate::uninstall`).
struct UninstallAsk {
    machine_id: String,
    name: String,
    /// What was typed so far.
    typed: String,
    /// Who is signed in there, if the helper said.
    user: Option<String>,
    focus: bool,
}

struct Renaming {
    machine_id: String,
    text: String,
    focus: bool,
}

/// A choice in the status bar's account menu.
enum AccountAction {
    Switch(usize),
    Add,
    SignOut,
}

struct GrantForm {
    open: bool,
    minutes: u64,
    view_only: bool,
    label: String,
    result: Option<String>,
}

impl Default for GrantForm {
    fn default() -> Self {
        GrantForm {
            open: false,
            minutes: 120,
            view_only: true,
            label: String::new(),
            result: None,
        }
    }
}

pub struct ViewerApp {
    opts: ViewerOptions,
    /// Held while this app runs: no second app for the same user.
    app_lock: Option<crate::instance::AppLock>,
    /// What later starts of the app ask (show the window, open a link).
    later_starts: Option<std::sync::mpsc::Receiver<crate::instance::AppRequest>>,
    /// The main window got its start-up size from the monitor ([`main_window_size`]).
    sized: bool,
    /// When [`ViewerApp::size_main_window`] first looked.
    sized_at: Option<Instant>,
    cfg: ViewerConfig,
    cfg_path: Option<PathBuf>,
    layouts: LayoutStore,
    layouts_path: Option<PathBuf>,
    layouts_dirty: Option<Instant>,
    server_input: String,
    password_input: String,
    link_input: String,
    overview: Option<Overview>,
    overview_err: Option<String>,
    job_overview: Option<Job<Overview>>,
    job_login: Option<Job<String>>,
    job_grant: Option<Job<String>>,
    job_revoke: Option<Job<()>>,
    job_rename: Option<Job<()>>,
    job_notes: Option<Job<()>>,
    /// The open "Notes" window (from the list's right-click menu).
    notes_edit: Option<NotesEdit>,
    /// The open "Tags" dialog.
    tags_edit: Option<TagsEdit>,
    /// Tag changes on their way to the relay: what to tell when done.
    job_tags: Vec<Job<String>>,
    /// Tags picked above the list (left click = with it, right click = without
    /// it): only computers matching every pick are shown.
    tag_filter: HashMap<String, TagPick>,
    /// "Warnings" / "UPS" picked above the list.
    state_filter: StateFilter,
    /// "Update" / "Update all" of helpers: what to tell the administrator.
    job_update: Option<Job<String>>,
    /// Switching "Locate" on or off: the new state.
    job_locate: Option<Job<bool>>,
    /// "Wake up" asked for this computer; the answer names who sends the signal.
    job_wake: Option<Job<(String, Vec<String>)>>,
    /// What the left panel lists (administrators: computers, users or settings).
    list_tab: ListTab,
    /// The user picked in the Users list (account id).
    selected_user: Option<String>,
    /// Access given / taken away: (user id, name, hours, until).
    job_access: Option<Job<(String, String, u64, u64)>>,
    /// A person asked for access: when.
    job_ask: Option<Job<u64>>,
    /// Restart / shut down waiting for the administrator's yes.
    power_ask: Option<PowerAsk>,
    /// Restart / shut down sent: (computer name, what) when the helper took it.
    job_power: Option<Job<(String, PowerAction)>>,
    uninstall_ask: Option<UninstallAsk>,
    /// Uninstall sent: the computer's name when done.
    job_uninstall: Option<Job<String>>,
    /// "Run self-test" waiting for the administrator's yes: (machine id, name).
    ups_ask: Option<(String, String)>,
    /// UPS self-test sent to this machine id: done when its helper started it.
    job_ups_test: Option<(String, Job<()>)>,
    ups_note: Option<UpsTestNote>,
    /// When the selected computer is used (administrators; `crate::activity_history`).
    history: Option<HistoryState>,
    job_history: Option<Job<(String, crate::activity_history::HistoryView)>>,
    /// The day-by-day part of the history card is open; `history_all`: every
    /// day kept, not just the last month.
    history_open: bool,
    history_all: bool,
    /// Computers whose "Locate" icon was clicked: highlighted until then.
    located_until: HashMap<String, Instant>,
    /// A computer just located: scroll the list to it once.
    scroll_to: Option<String>,
    /// "Take screenshot" from a screen preview: where the PNG was saved.
    job_save_shot: Option<Job<PathBuf>>,
    renaming: Option<Renaming>,
    last_refresh: Option<Instant>,
    selected: Option<String>,
    preview: Option<PreviewState>,
    /// The last preview pictures of each computer left (in memory only): drawn
    /// faded behind the loading animation when it is selected again.
    preview_memory: HashMap<String, HashMap<u8, egui::TextureHandle>>,
    job_preview: Option<Job<PreviewResult>>,
    search: String,
    /// The computer list's scroll position last frame (a scroll closes a row's menu).
    list_offset: f32,
    sessions: Vec<OpenSession>,
    next_session: u64,
    grant: GrantForm,
    toast: Option<(String, Instant)>,
    updater: Updater,
    /// Claude Desktop on this computer and whether `farlink mcp` is in its
    /// settings ([`crate::claude_desktop`]), looked at again every 10 s.
    claude: Option<(crate::claude_desktop::State, Instant)>,
    /// Claude Desktop's settings folders, set by tests; `None` = this computer's.
    claude_folders: Option<Vec<PathBuf>>,
    frames: u64,
    shot_requested: bool,
    shot_done: Arc<AtomicBool>,
    demo: bool,
    /// The icon in the system tray (not in screenshots).
    tray: Option<Tray>,
    /// The main window is hidden in the tray.
    hidden: bool,
    /// Started with `--tray`: hide the window in the first frame.
    hide_pending: bool,
    /// Last time anyone used the main window (for restarting into an update).
    last_input: Instant,
    /// Gives memory back once connections closed or the window is hidden.
    memory: crate::memory::Releaser,
}

/// Sample computers for the demo mode and screenshots.
/// "up 12 min", "up 5 h 3 min", "up 3 d 4 h": how long a computer has been running.
fn uptime_text(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("up {m} min"),
        (0, _) if m == 0 => format!("up {h} h"),
        (0, _) => format!("up {h} h {m} min"),
        (_, 0) => format!("up {d} d"),
        _ => format!("up {d} d {h} h"),
    }
}

pub fn sample_overview() -> Overview {
    let mon = |i: u8, x: i32, w: u32, h: u32| MonitorInfo {
        index: i,
        name: format!("DISPLAY{}", i + 1),
        x,
        y: 0,
        width: w,
        height: h,
        primary: i == 0,
    };
    let now = now_secs();
    let m = |id: &str,
             name: &str,
             host: &str,
             os: &str,
             mons: Vec<MonitorInfo>,
             online: bool,
             seen: u64| MachineView {
        machine: MachineSummary {
            id: id.into(),
            name: name.into(),
            hostname: host.into(),
            os: os.into(),
            version: crate::VERSION.into(),
            monitors: mons,
            last_seen: now - seen,
            users: Vec::new(),
            notes: String::new(),
            tags: Vec::new(),
        },
        online,
        sessions: 0,
        up_to_date: true,
        user_names: Vec::new(),
        updating: false,
        update_error: None,
        stats: online.then(crate::sysstat::demo_stats),
        load: Vec::new(),
        located: None,
        can_wake: !online,
        waking: false,
        asleep: false,
        activity: online.then(crate::activity::Activity::default),
        disk_health: None,
        ups: None,
        added: None,
    };
    const G: u64 = 1 << 30;
    let disk = |name: &str, total: u64, free: u64| crate::sysstat::DiskStat {
        name: name.into(),
        total: total * G,
        free: free * G,
    };
    let mut anna = m(
        "demo-anna",
        "Anna's laptop",
        "ANNA-NB",
        "Windows 11 Home",
        vec![mon(0, 0, 1920, 1080)],
        true,
        0,
    );
    anna.machine.users = vec!["demo-user-anna".into()];
    anna.user_names = vec!["Anna".into()];
    // Someone is typing on Anna's laptop; the reception mostly uses the mouse.
    anna.activity = Some(crate::activity::Activity {
        mouse: 46.0,
        keys: 640,
    });
    // Hidden switch for screenshots: Anna just clicked the Locate icon.
    let locate_shot = std::env::var_os("FARLINK_SHOT_LOCATE").is_some();
    if locate_shot {
        anna.located = Some(2);
    }
    if let Some(s) = anna.stats.as_mut() {
        s.ifaces = vec![crate::sysstat::NetIface {
            name: "Wi-Fi".into(),
            addrs: vec!["192.168.1.34".into()],
            ..Default::default()
        }];
    }
    // One helper behind the published version, to show the "Update" button.
    let mut srv = m(
        "demo-srv",
        "Accounting server",
        "ACC-SRV16",
        "Windows Server 2016",
        vec![mon(0, 0, 1920, 1080)],
        true,
        0,
    );
    srv.machine.version = "0.0.9".into();
    srv.up_to_date = false;
    srv.machine.notes =
        "Backups run at 02:00, do not restart at night.\nUPS in the server room.".into();
    if let Some(s) = srv.stats.as_mut() {
        s.cpu = 94.0;
        s.mem_used = 15 * G;
        s.disks = vec![disk("C:", 120, 7), disk("D:", 2000, 860)];
        s.user = Some("ACME\\backup".into());
        s.ifaces = vec![crate::sysstat::NetIface {
            name: "Ethernet".into(),
            addrs: vec!["10.0.5.16".into(), "fd00::16".into()],
            ..Default::default()
        }];
        s.joined = Some(crate::sysstat::Joined::Domain("acme.local".into()));
    }
    let mut office = m(
        "demo-office",
        "Office PC",
        "OFFICE-PC",
        "Windows 11 Pro 23H2 (build 22631)",
        vec![mon(0, 0, 1600, 900), mon(1, 1600, 1280, 1024)],
        true,
        0,
    );
    office.machine.notes = "Reception, printer on USB".into();
    office.activity = Some(crate::activity::Activity {
        mouse: 9.5,
        keys: 12,
    });
    if let Some(s) = office.stats.as_mut() {
        s.disks = vec![disk("C:", 476, 212)];
        s.user = Some("Reception".into());
        s.ifaces = vec![
            crate::sysstat::NetIface {
                name: "Ethernet".into(),
                addrs: vec!["192.168.10.21".into()],
                ..Default::default()
            },
            crate::sysstat::NetIface {
                name: "Wi-Fi".into(),
                addrs: vec!["192.168.20.57".into()],
                ..Default::default()
            },
        ];
        s.joined = Some(crate::sysstat::Joined::Workgroup("WORKGROUP".into()));
    }
    // Disk health: the office PC has a disk to watch, the server one to replace.
    {
        use crate::disk_health::{DiskStore, Health, PhysicalDisk};
        const DAY: u64 = 86_400;
        let mut disks = DiskStore::default();
        disks.record(
            "demo-office",
            crate::disk_health::demo_disks(),
            now - 2 * 3600,
        );
        disks.record(
            "demo-anna",
            crate::disk_health::demo_disks()[..1].to_vec(),
            now - 40 * 60,
        );
        let ssd = PhysicalDisk {
            model: "INTEL SSDSC2KB240G8".into(),
            serial: "PHYF0123".into(),
            media: "SSD".into(),
            bus: "SATA".into(),
            size: 240_000_000_000,
            health: Health::Healthy,
            volumes: vec!["C:".into()],
            wear: Some(83),
            temp: Some(36),
            hours: Some(52_300),
            read_errors: Some(0),
            write_errors: Some(0),
            ..Default::default()
        };
        let hdd = |errors: u64| PhysicalDisk {
            model: "ST2000DM008-2FR102".into(),
            serial: "ZFL1ABCD".into(),
            media: "HDD".into(),
            bus: "SATA".into(),
            size: 2_000_000_000_000,
            health: Health::Healthy,
            volumes: vec!["D:".into()],
            temp: Some(44),
            hours: Some(38_900),
            read_errors: Some(errors),
            write_errors: Some(0),
            ..Default::default()
        };
        disks.record("demo-srv", vec![ssd.clone(), hdd(8)], now - 12 * DAY);
        disks.record("demo-srv", vec![ssd, hdd(57)], now - 3 * 3600);
        for m in [&mut office, &mut anna, &mut srv] {
            m.disk_health = disks.report(&m.machine.id, now);
        }
    }
    // UPS batteries: the office PC's is fine, the server's must be replaced,
    // Anna's laptop runs on battery right now.
    {
        use crate::ups::{TestResult, Ups, UpsStore, demo_ups};
        const DAY: u64 = 86_400;
        let mut ups = UpsStore::default();
        ups.record("demo-office", vec![demo_ups()], now - 400 * DAY);
        ups.record("demo-office", vec![demo_ups()], now - 60);
        let worn = |runtime: u32| Ups {
            model: "CP1350PFCLCD".into(),
            runtime: Some(runtime),
            load: Some(31),
            watts: Some(810),
            test: Some(TestResult::Error),
            ..demo_ups()
        };
        ups.record("demo-srv", vec![worn(1260)], now - 3 * 365 * DAY - 40 * DAY);
        ups.record("demo-srv", vec![worn(1180)], now - 200 * DAY);
        let mut bad = worn(420);
        bad.replace_battery = true;
        ups.record("demo-srv", vec![bad], now - 2 * 3600);
        let cut = Ups {
            model: "BR700G".into(),
            maker: "APC".into(),
            on_battery: true,
            charge: Some(64),
            runtime: Some(710),
            load: Some(18),
            watts: Some(410),
            input_volts: Some(0.0),
            test: None,
            shutdown_at: Some(10),
            ..demo_ups()
        };
        ups.record(
            "demo-anna",
            vec![Ups {
                on_battery: false,
                charge: Some(100),
                runtime: Some(1900),
                ..cut.clone()
            }],
            now - 20 * DAY,
        );
        ups.record("demo-anna", vec![cut], now - 7 * 60);
        for m in [&mut office, &mut anna, &mut srv] {
            m.ups = ups.report(&m.machine.id, now);
        }
    }
    let mut o = Overview {
        machines: vec![
            office,
            srv,
            MachineView {
                // Added this morning: marked "new" in the list.
                added: Some(3 * 3600 + 12 * 60),
                ..m(
                    "demo-ubuntu",
                    "Design workstation",
                    "design-ws",
                    "Ubuntu 22.04.4 LTS",
                    vec![mon(0, 0, 2560, 1440), mon(1, 2560, 1920, 1080)],
                    true,
                    0,
                )
            },
            anna,
            MachineView {
                asleep: true,
                ..m(
                    "demo-front",
                    "Front desk",
                    "FRONTDESK",
                    "Windows 10 Pro",
                    vec![mon(0, 0, 1366, 768)],
                    false,
                    3 * 3600,
                )
            },
        ],
        grants: vec![],
        sessions: vec![],
        install_url: "https://remote.example.com/install/sample".into(),
        install_created: 0,
        server_version: crate::VERSION.into(),
        release_version: Some(crate::VERSION.into()),
        now,
        role: "admin".into(),
        user_name: "Administrator".into(),
        user_id: String::new(),
        users: vec![crate::server::UserView {
            id: "demo-user-anna".into(),
            name: "Anna".into(),
            login: "anna".into(),
            role: "user".into(),
            install_url: "https://remote.example.com/install/sample-anna".into(),
            machines: vec!["demo-anna".into()],
            access_until: now + 5 * 3600,
            access_asked: 0,
        }],
        server_update: crate::server_update::UpdateStatus {
            version: crate::VERSION.into(),
            source: Some("example/farlink".into()),
            last_check: Some(now - 20 * 60),
            last_check_ok: true,
            last_check_result: format!("up to date (latest release {})", crate::VERSION),
            last_update: Some(now - 3 * 86400),
            last_update_from: Some("0.0.9".into()),
            checking: false,
        },
        slow_after_pause_fix: None,
        locate: locate_shot,
        tags: vec![
            Tag {
                id: "demo-tag-office".into(),
                name: "Office".into(),
                color: "blue".into(),
            },
            Tag {
                id: "demo-tag-servers".into(),
                name: "Servers".into(),
                color: "red".into(),
            },
            Tag {
                id: "demo-tag-wol".into(),
                name: "WoL".into(),
                color: "teal".into(),
            },
        ],
        admin_off: false,
        announcement: None,
        access_until: 0,
        access_asked: 0,
    };
    for (id, tags) in [
        ("demo-office", &["demo-tag-office", "demo-tag-wol"][..]),
        ("demo-srv", &["demo-tag-servers"][..]),
        ("demo-front", &["demo-tag-office", "demo-tag-wol"][..]),
    ] {
        if let Some(m) = o.machines.iter_mut().find(|m| m.machine.id == id) {
            m.machine.tags = tags.iter().map(|t| t.to_string()).collect();
        }
    }
    // Someone works on the server through an AI assistant; Anna's laptop is
    // watched by an administrator.
    for (id, who, view_only, mcp, ago) in [
        ("demo-srv", "Artem", false, true, 4 * 60),
        ("demo-anna", "Administrator", true, false, 17 * 60),
    ] {
        if let Some(m) = o
            .machines
            .iter_mut()
            .find(|m| m.machine.id == id && m.online)
        {
            m.sessions += 1;
            o.sessions.push(
                serde_json::to_value(SessionView {
                    id: format!("demo-session-{id}"),
                    machine_id: id.into(),
                    who: who.into(),
                    view_only,
                    started: now - ago,
                    direct: false,
                    mcp,
                    rtt_ms: None,
                    grant: None,
                    user: None,
                })
                .unwrap(),
            );
        }
    }
    for (i, mv) in o.machines.iter_mut().enumerate() {
        if let Some(s) = &mv.stats {
            let mem = s.mem_used as f32 * 100.0 / s.mem_total.max(1) as f32;
            mv.load = crate::sysstat::demo_load(now, s.cpu, mem, i as u32);
        }
    }
    // Hidden switch for screenshots: what Anna (a user, not an administrator) sees.
    if std::env::var_os("FARLINK_SHOT_USER").is_some() {
        sample_as_user(&mut o);
    }
    o
}

/// The sample as Anna sees it: a user given three of the computers.
fn sample_as_user(o: &mut Overview) {
    const ANNA: &str = "demo-user-anna";
    for m in o
        .machines
        .iter_mut()
        .filter(|m| ["demo-office", "demo-anna", "demo-front"].contains(&m.machine.id.as_str()))
    {
        if !m.machine.users.iter().any(|u| u == ANNA) {
            m.machine.users.push(ANNA.into());
        }
    }
    crate::server::only_for_user(o, ANNA, "Anna".into());
    if std::env::var_os("FARLINK_SHOT_NO_ACCESS").is_some() {
        // Not let in right now: an empty list and "Ask for access".
        o.machines.clear();
    } else {
        o.access_until = o.now + 5 * 3600;
    }
}

impl ViewerApp {
    pub fn new(ctx: &egui::Context, opts: ViewerOptions) -> ViewerApp {
        style(ctx);
        let screenshot = opts.screenshot.is_some();
        let dir = viewer_dir();
        let (cfg_path, layouts_path) = if screenshot {
            (None, None)
        } else {
            (
                Some(dir.join("viewer.json")),
                Some(dir.join("layouts.json")),
            )
        };
        let cfg: ViewerConfig = cfg_path
            .as_ref()
            .map(|p| load_json::<ViewerConfig>(p).upgraded())
            .unwrap_or_default();
        let layouts = layouts_path
            .as_ref()
            .map(|p| LayoutStore::load(p))
            .unwrap_or_default();
        let demo = opts.demo || screenshot;
        let mut app = ViewerApp {
            sized: false,
            sized_at: None,
            server_input: cfg.server_url.clone(),
            cfg,
            cfg_path,
            layouts,
            layouts_path,
            layouts_dirty: None,
            password_input: String::new(),
            link_input: String::new(),
            overview: None,
            overview_err: None,
            job_overview: None,
            job_login: None,
            job_grant: None,
            job_revoke: None,
            job_rename: None,
            job_notes: None,
            notes_edit: None,
            tags_edit: None,
            job_tags: Vec::new(),
            tag_filter: HashMap::new(),
            state_filter: StateFilter::default(),
            job_update: None,
            job_locate: None,
            job_wake: None,
            list_tab: ListTab::Computers,
            selected_user: None,
            job_access: None,
            job_ask: None,
            power_ask: None,
            job_power: None,
            uninstall_ask: None,
            job_uninstall: None,
            ups_ask: None,
            job_ups_test: None,
            history: None,
            job_history: None,
            history_open: false,
            history_all: false,
            ups_note: None,
            located_until: HashMap::new(),
            scroll_to: None,
            job_save_shot: None,
            renaming: None,
            last_refresh: None,
            selected: None,
            preview: None,
            preview_memory: HashMap::new(),
            job_preview: None,
            search: String::new(),
            list_offset: 0.0,
            sessions: Vec::new(),
            next_session: 1,
            grant: GrantForm::default(),
            toast: None,
            updater: Updater::default(),
            claude: None,
            claude_folders: None,
            frames: 0,
            shot_requested: false,
            shot_done: Arc::new(AtomicBool::new(false)),
            demo,
            tray: None,
            hidden: false,
            last_input: Instant::now(),
            memory: Default::default(),
            hide_pending: false,
            opts,
            app_lock: None,
            later_starts: None,
        };
        if demo {
            let o = sample_overview();
            app.note_located(&o);
            app.overview = Some(o);
            app.selected = Some("demo-office".into());
            // Hidden switch for checking the disk health card (the server's).
            // FARLINK_SHOT_UPS: its UPS card (a battery to replace).
            let disks_shot = std::env::var_os("FARLINK_SHOT_DISKS").is_some()
                || std::env::var_os("FARLINK_SHOT_UPS").is_some();
            // FARLINK_SHOT_HISTORY: the Office PC's activity history, day by day.
            let history_shot = std::env::var_os("FARLINK_SHOT_HISTORY").is_some();
            app.history_open = history_shot;
            let disks_shot = disks_shot || history_shot;
            if history_shot {
                app.selected = Some("demo-office".into());
            }
            // FARLINK_SHOT_IN_USE: the server, which an assistant controls (who is connected).
            if (disks_shot && !history_shot) || std::env::var_os("FARLINK_SHOT_IN_USE").is_some() {
                app.selected = Some("demo-srv".into());
            }
            // Hidden switch for checking the preview of a selected computer (no session open).
            if screenshot && !disks_shot && std::env::var_os("FARLINK_SHOT_PREVIEW").is_none() {
                app.open_session(
                    ctx,
                    Target::Demo,
                    Some("demo-office".into()),
                    "Office PC".into(),
                    false,
                );
                if std::env::var_os("FARLINK_SHOT_FILES").is_some() {
                    app.sessions[0].open_files();
                }
                if std::env::var_os("FARLINK_SHOT_SHELL").is_some() {
                    app.sessions[0].files_only = true;
                    app.sessions[0].shell = Some(ShellView::new(1));
                }
                // Hidden switch for checking the rename dialog's look.
                if std::env::var_os("FARLINK_SHOT_RENAME").is_some() {
                    app.renaming = Some(Renaming {
                        machine_id: "demo-office".into(),
                        text: "Office PC".into(),
                        focus: true,
                    });
                }
                if std::env::var_os("FARLINK_SHOT_POWER").is_some() {
                    app.power_ask = Some(PowerAsk {
                        machine_id: "demo-office".into(),
                        name: "Office PC".into(),
                        action: PowerAction::Restart,
                        user: Some("anna".into()),
                    });
                }
                if std::env::var_os("FARLINK_SHOT_UNINSTALL").is_some() {
                    app.uninstall_ask = Some(UninstallAsk {
                        machine_id: "demo-office".into(),
                        name: "Office PC".into(),
                        typed: "Office".into(),
                        user: Some("anna".into()),
                        focus: false,
                    });
                }
                if std::env::var_os("FARLINK_SHOT_TAGS").is_some() {
                    app.tags_edit = Some(TagsEdit::new(Some("demo-anna".into())));
                }
                if std::env::var_os("FARLINK_SHOT_SETTINGS").is_some() {
                    app.list_tab = ListTab::Settings;
                }
                // The Users tab, Olga asking for access.
                if std::env::var_os("FARLINK_SHOT_USERS").is_some()
                    && let Some(o) = app.overview.as_mut()
                {
                    o.users.push(UserView {
                        id: "demo-user-olga".into(),
                        name: "Olga".into(),
                        login: "olga".into(),
                        role: "user".into(),
                        install_url: String::new(),
                        machines: vec!["demo-front".into(), "demo-office".into()],
                        access_until: 0,
                        access_asked: o.now - 7 * 60,
                    });
                    app.list_tab = ListTab::Users;
                }
                if std::env::var_os("FARLINK_SHOT_TAG_FILTER").is_some() {
                    app.tag_filter
                        .insert("demo-tag-office".into(), TagPick::With);
                    app.tag_filter
                        .insert("demo-tag-servers".into(), TagPick::Without);
                }
            }
        }
        if let Some(link) = app.opts.open_link.clone() {
            app.open_link(ctx, &link);
        }
        if !screenshot && !app.demo {
            for exe in app_exe().ok().into_iter().chain(crate::update::user_copy()) {
                crate::update::cleanup_old(&exe);
            }
            app.updater
                .start(ctx, &app.cfg.server_url, app.cfg.auto_update);
        }
        if !screenshot {
            app.setup_autostart();
            let retry = if app.opts.start_hidden {
                crate::tray::RETRY_AT_LOGIN
            } else {
                Duration::from_secs(5)
            };
            app.tray = Some(Tray::start(ctx, crate::autostart::is_enabled(), retry));
        }
        // Hidden in the first frame (a command sent from here is lost).
        app.hide_pending = app.opts.start_hidden && app.tray.is_some();
        app
    }

    /// Switches "Start at login" on once, on the first start of an installed
    /// app (not development builds or the demo), and keeps it pointing at
    /// this exe.
    fn setup_autostart(&mut self) {
        let Ok(exe) = app_exe() else { return };
        if !self.cfg.autostart_set_up && !self.demo && !cfg!(debug_assertions) {
            match crate::autostart::set(true, &exe) {
                Ok(()) => {
                    self.cfg.autostart_set_up = true;
                    self.save_cfg();
                }
                Err(e) => log::warn!("start at login: {e:#}"),
            }
        } else if let Err(e) = crate::autostart::refresh(&exe) {
            log::warn!("start at login: {e:#}");
        }
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.hidden = true;
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Visible(false));
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Focus);
    }

    /// Tray clicks, and closing the main window (hides it while there is a tray).
    fn tray_step(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.hide_pending) {
            self.hide_window(ctx);
        }
        while let Some(event) = self.tray.as_ref().and_then(Tray::try_recv) {
            match event {
                TrayEvent::Open => self.show_window(ctx),
                TrayEvent::ToggleAutostart => {
                    let on = !crate::autostart::is_enabled();
                    match app_exe()
                        .map_err(anyhow::Error::from)
                        .and_then(|exe| crate::autostart::set(on, &exe))
                    {
                        Ok(()) => {
                            self.cfg.autostart_set_up = true;
                            self.save_cfg();
                        }
                        Err(e) => {
                            self.toast = Some((format!("Start at login: {e:#}"), Instant::now()))
                        }
                    }
                    if let Some(t) = &self.tray {
                        t.set_autostart(crate::autostart::is_enabled());
                    }
                }
                TrayEvent::Quit => quit_app(ctx),
            }
        }
        while let Some(req) = self.later_starts.as_ref().and_then(|rx| rx.try_recv().ok()) {
            use crate::instance::AppRequest;
            match req {
                AppRequest::Quit => quit_app(ctx),
                AppRequest::Show => self.show_window(ctx),
                AppRequest::Open(link) => {
                    self.show_window(ctx);
                    self.open_link(ctx, &link);
                }
            }
        }
        let status = self.tray.as_ref().map(Tray::status);
        // Started hidden but there is no tray to bring it back: show the window.
        if self.hidden && status == Some(TrayStatus::Failed) {
            self.show_window(ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !QUITTING.load(Ordering::SeqCst) {
            if status == Some(TrayStatus::Ready) {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.hide_window(ctx);
            } else {
                QUITTING.store(true, Ordering::SeqCst);
            }
        }
        if QUITTING.load(Ordering::SeqCst)
            && let Some(t) = self.tray.take()
        {
            t.shutdown();
        }
    }

    fn signed_in(&self) -> bool {
        self.cfg.admin_token.is_some() && !self.cfg.server_url.is_empty()
    }

    fn api(&self) -> Option<Api> {
        Some(Api {
            server: self.cfg.server_url.clone(),
            token: self.cfg.admin_token.clone()?,
        })
    }

    /// How the server named the sign-in in use, and whether it is an
    /// administrator (from the last overview; guessed before one came).
    fn current_who(&self) -> (String, bool) {
        match &self.overview {
            Some(o) if !self.demo => (o.user_name.clone(), o.role == "admin"),
            _ => (String::new(), self.cfg.user_name.is_empty()),
        }
    }

    /// Forget everything shown for the account in use: another one (or the
    /// sign-in card) comes next. Open connections keep running.
    fn leave_account(&mut self) {
        self.overview = None;
        self.overview_err = None;
        self.job_overview = None;
        self.job_login = None;
        self.job_preview = None;
        self.preview = None;
        self.preview_memory.clear();
        self.selected = None;
        self.list_tab = ListTab::Computers;
        self.selected_user = None;
        self.job_access = None;
        self.job_ask = None;
        self.tag_filter.clear();
        self.state_filter = StateFilter::default();
        self.located_until.clear();
        self.scroll_to = None;
        self.renaming = None;
        self.notes_edit = None;
        self.tags_edit = None;
        self.grant = GrantForm::default();
        self.search.clear();
        self.last_refresh = None;
        self.password_input.clear();
        self.server_input = self.cfg.server_url.clone();
    }

    /// Use the remembered sign-in number `i` (status bar menu or sign-in card).
    fn switch_account(&mut self, ctx: &egui::Context, i: usize) {
        let (display, admin) = self.current_who();
        self.leave_account();
        if self.cfg.switch_account(i, &display, admin) {
            self.demo = false;
            self.server_input = self.cfg.server_url.clone();
            self.save_cfg();
            self.refresh(ctx);
        }
    }

    /// "Add account": the one in use is kept for switching back, the
    /// sign-in card asks for the new one (same server filled in).
    fn add_account(&mut self) {
        let (display, admin) = self.current_who();
        self.cfg.set_current_aside(&display, admin);
        self.leave_account();
        self.save_cfg();
    }

    /// "Sign out": ends the sign-in in use on the server; the others stay.
    fn sign_out(&mut self) {
        if let Some(api) = self.api() {
            std::thread::spawn(move || api.logout());
        }
        self.cfg.admin_token = None;
        self.leave_account();
        self.save_cfg();
    }

    fn save_cfg(&self) {
        self.updater.set_server(&self.cfg.server_url);
        if let Some(p) = &self.cfg_path
            && let Err(e) = save_json(p, &self.cfg)
        {
            log::warn!("saving settings: {e}");
        }
    }

    /// Remembers which computers' "Locate" icon was clicked (the server says
    /// how long ago), and tells about the ones new since the last refresh.
    fn note_located(&mut self, o: &Overview) {
        let new = update_located(&mut self.located_until, o, Instant::now());
        if let Some(m) = new
            .first()
            .and_then(|id| o.machines.iter().find(|m| &m.machine.id == id))
        {
            self.scroll_to = Some(m.machine.id.clone());
            let who = m
                .stats
                .as_ref()
                .and_then(|s| s.user.clone())
                .map(|u| format!(" ({u})"))
                .unwrap_or_default();
            self.toast(format!("Located: {}{who}", m.machine.name));
        }
    }

    /// Is this computer highlighted because its "Locate" icon was clicked?
    fn is_located(&self, id: &str) -> bool {
        self.located_until
            .get(id)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Show or hide the "Locate" tray icon on every computer.
    fn start_locate(&mut self, ctx: &egui::Context, on: bool) {
        if self.demo {
            if let Some(o) = self.overview.as_mut() {
                o.locate = on;
            }
            self.toast(if on {
                "Locate is on (sample computers)"
            } else {
                "Locate is off (sample computers)"
            });
            return;
        }
        let Some(api) = self.api() else { return };
        self.job_locate = Some(spawn_job(ctx, move || api.set_locate(on).map(|()| on)));
    }

    /// An administrator lets a person use their computers for `hours`, or
    /// takes it away (0). Sample computers: only shown.
    fn start_user_access(&mut self, ctx: &egui::Context, user_id: &str, hours: u64) {
        let Some(o) = self.overview.as_mut() else { return };
        let Some(u) = o.users.iter_mut().find(|u| u.id == user_id) else {
            return;
        };
        let name = u.name.clone();
        if self.demo {
            u.access_until = if hours == 0 { 0 } else { o.now + hours * 3600 };
            u.access_asked = 0;
            let until = u.access_until;
            self.toast(if hours > 0 {
                format!("{name} can use their computers until {} (sample)", clock_at(until))
            } else {
                format!("{name} has no access now (sample)")
            });
            return;
        }
        let Some(api) = self.api() else { return };
        let id = user_id.to_string();
        self.job_access = Some(spawn_job(ctx, move || {
            api.set_user_access(&id, hours).map(|until| (id, name, hours, until))
        }));
    }

    /// A person asks the administrators for access.
    fn start_ask_access(&mut self, ctx: &egui::Context) {
        if self.demo {
            if let Some(o) = self.overview.as_mut() {
                o.access_asked = o.now;
            }
            return;
        }
        let Some(api) = self.api() else { return };
        self.job_ask = Some(spawn_job(ctx, move || api.ask_access()));
    }

    /// "Computers" / "Users" / "Settings" above the left list (administrators only).
    fn list_tabs(&mut self, ui: &mut egui::Ui) {
        let asking = self.overview.as_ref().map_or(0, |o| o.users.iter().filter(|u| is_asking(u)).count());
        ui.horizontal(|ui| {
            let users = if asking > 0 { format!("Users · {asking} asking") } else { "Users".to_string() };
            for (tab, label, hint) in [
                (ListTab::Computers, "Computers".to_string(), "Every computer"),
                (ListTab::Users, users, "Users and their access: let them use their computers for the next hours"),
                (ListTab::Settings, "Settings".to_string(), "Settings of Farlink on this computer"),
            ] {
                let mut text = RichText::new(label).size(15.0);
                if tab == ListTab::Users && asking > 0 {
                    text = text.color(AMBER);
                }
                let r = ui
                    .add(egui::Button::selectable(self.list_tab == tab, text).min_size(Vec2::new(120.0, 30.0)))
                    .on_hover_text(hint);
                if r.clicked() {
                    self.list_tab = tab;
                }
            }
        });
    }

    /// The Users tab: people (role User) with their access, asking ones
    /// first, in rows drawn like the computer list's (`user_row`).
    fn users_list(&mut self, ui: &mut egui::Ui) {
        let Some(ov) = &self.overview else { return };
        let now = ov.now;
        let people = people_in_order(&ov.users);
        if self.selected_user.as_ref().is_none_or(|id| !people.iter().any(|u| u.id == *id)) {
            self.selected_user = people.first().map(|u| u.id.clone());
        }
        let let_in = people.iter().filter(|u| now < u.access_until).count();
        let asking = people.iter().filter(|u| is_asking(u)).count();
        if !people.is_empty() {
            let mut count = format!("{let_in} WITH ACCESS OF {}", people.len());
            if asking > 0 {
                count.push_str(&format!(" · {asking} ASKING"));
            }
            ui.label(RichText::new(count).size(11.0).color(MUTED));
            ui.add_space(2.0);
        }
        let mut clicked = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if people.is_empty() {
                ui.label(RichText::new("No users yet. Add them in the web admin, under Users.").color(MUTED));
            }
            for u in &people {
                let selected = self.selected_user.as_deref() == Some(u.id.as_str());
                let names: Vec<&str> = user_machines(ov, u).iter().map(|m| m.machine.name.as_str()).collect();
                if user_row(ui, u, &names, selected, now).clicked() {
                    clicked = Some(u.id.clone());
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new("Administrators always have access.").color(MUTED));
        });
        if clicked.is_some() {
            self.selected_user = clicked;
        }
    }

    /// The picked user's details, laid out like a computer's: icon, name and
    /// state on top, the access buttons, then a card with their computers.
    fn user_card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let Some(ov) = &self.overview else { return };
        let Some(u) = ov.users.iter().find(|u| Some(&u.id) == self.selected_user.as_ref() && u.role == "user").cloned() else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("Choose a user on the left").color(MUTED).size(16.0));
            });
            return;
        };
        let now = ov.now;
        let computers: Vec<MachineView> = user_machines(ov, &u).into_iter().cloned().collect();
        let open = now < u.access_until;
        let busy = self.job_access.is_some();
        let mut set = None;
        let mut show_machine = None;
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
            paint_user_glyph(ui.painter(), r, user_fill(&u, now));
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&u.name).size(24.0).strong());
                    let (c, t) = user_state(&u, now);
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.5, c);
                    resp.on_hover_text(t);
                });
                let n = computers.len();
                ui.label(
                    RichText::new(format!(
                        "Sign-in: {} · user · {n} computer{}",
                        u.login,
                        if n == 1 { "" } else { "s" }
                    ))
                    .color(MUTED),
                );
                let (line, color) = access_line(&u, now);
                ui.label(RichText::new(line).color(color));
            });
        });
        ui.add_space(12.0);
        ui.label(RichText::new(if open { "Change it to, from now:" } else { "Let them use their computers for the next:" }).color(MUTED));
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.spacing_mut().interact_size.y = 34.0;
            for h in crate::grants::ACCESS_HOURS {
                let label = format!("{h} h");
                let b = if h == crate::grants::ACCESS_DEFAULT_HOURS {
                    primary(&label).min_size(Vec2::new(90.0, 34.0))
                } else {
                    egui::Button::new(RichText::new(&label).size(15.0)).min_size(Vec2::new(90.0, 34.0))
                };
                let r = ui
                    .add_enabled(!busy, b)
                    .on_hover_text(format!("Until {}", clock_at(now + h * 3600)));
                if r.clicked() {
                    set = Some(h);
                }
            }
            if open || is_asking(&u) {
                let (label, hint) = if open {
                    ("Take access away", "Their computers disappear from their list and open connections end now")
                } else {
                    ("Turn the request down", "They keep having no access; they can ask again")
                };
                let b = egui::Button::new(RichText::new(label).size(15.0).color(DANGER)).min_size(Vec2::new(160.0, 34.0));
                if ui.add_enabled(!busy, b).on_hover_text(hint).clicked() {
                    set = Some(0);
                }
            }
            if busy {
                spinner(ui);
            }
        });
        ui.add_space(14.0);
        card(ui, f32::INFINITY, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Their computers").size(16.0).strong());
                ui.label(RichText::new("chosen in the web admin").color(MUTED));
            });
            ui.add_space(6.0);
            if computers.is_empty() {
                ui.label(RichText::new("No computers given to them yet.").color(MUTED));
            }
            for m in &computers {
                let r = ui
                    .horizontal(|ui| {
                        let g = os_glyph(ui, &m.machine.os, 26.0, activity_fill(m));
                        ui.add_space(4.0);
                        let color = if m.online { TEXT } else { MUTED };
                        ui.label(RichText::new(&m.machine.name).size(15.0).color(color));
                        let state = if m.online {
                            "online".to_string()
                        } else {
                            format!("offline · {} ago", human_duration(now.saturating_sub(m.machine.last_seen)))
                        };
                        ui.label(RichText::new(state).color(MUTED));
                        g
                    })
                    .response;
                let r = ui
                    .interact(r.rect, ui.scope_id().with(("user-pc", &m.machine.id)), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Show this computer");
                if r.clicked() {
                    show_machine = Some(m.machine.id.clone());
                }
            }
        });
        if let Some(h) = set {
            self.start_user_access(ctx, &u.id, h);
        }
        if let Some(id) = show_machine {
            self.list_tab = ListTab::Computers;
            self.selected = Some(id.clone());
            self.scroll_to = Some(id);
        }
    }

    /// A person not let in right now: an empty list, why, and "Ask for access".
    fn no_access_ui(&mut self, ui: &mut egui::Ui) {
        let asked = self.overview.as_ref().map_or(0, |o| o.access_asked);
        ui.add_space(16.0);
        ui.label(RichText::new("No access right now").size(18.0).strong());
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "Your computers are listed only while an administrator lets you use them, for up to {} hours at a time. Ask any administrator for access for the next hours.",
                crate::grants::ACCESS_DEFAULT_HOURS
            ))
            .color(MUTED),
        );
        ui.add_space(12.0);
        if asked > 0 {
            ui.label(RichText::new(format!("You asked at {}.", clock_at(asked))).color(AMBER));
            ui.label(RichText::new("Your computers appear here as soon as an administrator lets you in.").color(MUTED));
        } else {
            let busy = self.job_ask.is_some();
            let r = ui
                .add_enabled(!busy, primary(if busy { "Asking..." } else { "Ask for access" }))
                .on_hover_text("Every administrator sees your request in Farlink");
            if r.clicked() {
                let ctx = ui.ctx().clone();
                self.start_ask_access(&ctx);
            }
        }
    }

    /// "Wake up": the relay asks a computer in the same LAN to send the
    /// Wake-on-LAN signal (`crate::wake`).
    fn start_wake(&mut self, ctx: &egui::Context, machine_id: &str, name: &str) {
        if self.demo {
            if let Some(m) = self
                .overview
                .as_mut()
                .and_then(|o| o.machines.iter_mut().find(|m| m.machine.id == machine_id))
            {
                m.waking = true;
            }
            self.toast(format!(
                "Waking {name} via Office PC (sample computers never wake)"
            ));
            return;
        }
        let Some(api) = self.api() else { return };
        let (id, name) = (machine_id.to_string(), name.to_string());
        self.job_wake = Some(spawn_job(ctx, move || api.wake(&id).map(|via| (name, via))));
    }

    /// Shows a tag change at once and sends it to the relay (sample
    /// computers: only shown).
    fn start_tag_op(&mut self, ctx: &egui::Context, op: TagOp) {
        let api = self.api();
        let Some(o) = self.overview.as_mut() else {
            return;
        };
        if self.demo {
            apply_tag_op(
                o,
                &op,
                &format!("demo-tag-{}", crate::util::random_token(4)),
            );
            return;
        }
        let Some(api) = api else { return };
        // A new tag shows once the relay gave it its id (next refresh).
        let put_on_tags = match &op {
            TagOp::Create {
                put_on: Some(id), ..
            } => o
                .machines
                .iter()
                .find(|m| m.machine.id == *id)
                .map(|m| m.machine.tags.clone()),
            _ => None,
        };
        if !matches!(op, TagOp::Create { .. }) {
            apply_tag_op(o, &op, "");
        }
        self.job_tags.push(spawn_job(ctx, move || match op {
            TagOp::Set { machine, tags } => api
                .set_machine_tags(&machine, &tags)
                .map(|()| String::new()),
            TagOp::Create {
                name,
                color,
                put_on,
            } => {
                let tag = api.create_tag(&name, &color)?;
                if let (Some(id), Some(mut tags)) = (put_on, put_on_tags) {
                    tags.push(tag.id);
                    api.set_machine_tags(&id, &tags)?;
                }
                Ok(format!("Tag \"{}\" made", tag.name))
            }
            TagOp::Edit { id, name, color } => api
                .edit_tag(&id, &name, &color)
                .map(|()| "Tag saved".into()),
            TagOp::Delete { id } => api.delete_tag(&id).map(|()| "Tag removed".into()),
        }));
    }

    fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now()));
    }

    /// Connections the other side ended (the remote computer restarted, access
    /// was withdrawn, ...) disappear on their own; the reason stays in a toast.
    /// A shell window stays open so its transcript can still be read.
    fn drop_ended_sessions(&mut self) {
        let mut ended = Vec::new();
        let mut saved = Vec::new();
        self.sessions.retain_mut(|s| {
            let reason = match &s.handle.shared.lock().unwrap().state {
                ConnState::Closed(reason) => reason.clone(),
                _ => return true,
            };
            if s.shell.is_some() {
                return true;
            }
            ended.push(format!("{}: {reason}", s.name));
            saved.extend(s.stop_recordings());
            false
        });
        if let Some(last) = ended.pop() {
            saved.insert(0, last);
        }
        if !saved.is_empty() {
            self.toast(saved.join("\n"));
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        if self.demo || self.job_overview.is_some() {
            return;
        }
        if let Some(api) = self.api() {
            self.job_overview = Some(spawn_job(ctx, move || api.overview()));
            self.last_refresh = Some(Instant::now());
        }
    }

    fn open_session(
        &mut self,
        ctx: &egui::Context,
        target: Target,
        machine_id: Option<String>,
        name: String,
        view_only: bool,
    ) {
        // One session per machine: a new connection replaces the old one
        // (shell windows have their own and stay).
        if let Some(id) = &machine_id {
            let mut saved = Vec::new();
            self.sessions.retain_mut(|s| {
                if s.machine_id.as_ref() != Some(id) || s.shell.is_some() {
                    return true;
                }
                saved.extend(s.stop_recordings());
                false
            });
            if !saved.is_empty() {
                self.toast(saved.join("\n"));
            }
        }
        self.start_session(ctx, target, machine_id, name, view_only);
    }

    /// Open a connection next to the ones already open.
    fn start_session(
        &mut self,
        ctx: &egui::Context,
        target: Target,
        machine_id: Option<String>,
        name: String,
        view_only: bool,
    ) {
        let c = ctx.clone();
        let quality = self.cfg.quality_for(machine_id.as_deref());
        let handle = SessionHandle::start(
            target,
            quality,
            view_only,
            Arc::new(move || repaint_for_session(&c)),
        );
        let session = OpenSession::new(
            self.next_session,
            handle,
            machine_id,
            name,
            quality,
            &self.cfg,
        );
        self.sessions.push(session);
        self.next_session += 1;
    }

    /// A new shell window on a computer (administrator): its own connection,
    /// no screens; several can be open at once.
    fn shell_machine(&mut self, ctx: &egui::Context, m: &MachineSummary) {
        let target = if self.demo {
            Target::Demo
        } else {
            let Some(api) = self.api() else { return };
            Target::Admin {
                server: api.server,
                token: api.token,
                machine_id: m.id.clone(),
                view_only: false,
                mcp: false,
            }
        };
        let number = self
            .sessions
            .iter()
            .filter(|s| s.machine_id.as_deref() == Some(m.id.as_str()))
            .filter_map(|s| s.shell.as_ref().map(|v| v.number))
            .max()
            .unwrap_or(0)
            + 1;
        self.start_session(ctx, target, Some(m.id.clone()), m.name.clone(), false);
        if let Some(s) = self.sessions.last_mut() {
            s.files_only = true; // nothing captured: the helper is told no screens are watched
            s.shell = Some(ShellView::new(number));
        }
    }

    /// Exchange files with a computer without seeing or controlling its screens.
    fn files_machine(&mut self, ctx: &egui::Context, m: &MachineSummary) {
        self.open_machine(ctx, m, false);
        if let Some(s) = self
            .sessions
            .last_mut()
            .filter(|s| s.machine_id.as_deref() == Some(m.id.as_str()))
        {
            s.files_only = true;
            s.open_files();
        }
    }

    fn connect_machine(&mut self, ctx: &egui::Context, m: &MachineSummary, view_only: bool) {
        // Control on a computer whose screens are open already: bring those
        // windows to the front (and take control if they only watched)
        // instead of connecting again.
        if !view_only
            && let Some(s) = self.sessions.iter_mut().find(|s| {
                s.machine_id.as_deref() == Some(m.id.as_str()) && s.shell.is_none() && !s.files_only
            })
        {
            if s.handle.shared.lock().unwrap().view_only {
                s.handle.set_view_only(false);
            }
            s.raise = true;
            ctx.request_repaint();
            return;
        }
        self.open_machine(ctx, m, view_only);
    }

    /// A new connection to a computer, replacing the one open to it.
    fn open_machine(&mut self, ctx: &egui::Context, m: &MachineSummary, view_only: bool) {
        if self.demo {
            self.open_session(
                ctx,
                Target::Demo,
                Some(m.id.clone()),
                m.name.clone(),
                view_only,
            );
            return;
        }
        let Some(api) = self.api() else { return };
        let target = Target::Admin {
            server: api.server,
            token: api.token,
            machine_id: m.id.clone(),
            view_only,
            mcp: false,
        };
        self.open_session(ctx, target, Some(m.id.clone()), m.name.clone(), view_only);
    }

    fn open_link(&mut self, ctx: &egui::Context, link: &str) {
        match parse_link(link) {
            Some(g) => {
                self.cfg.remember_link(link.trim());
                self.save_cfg();
                let name = format!(
                    "Link to {}",
                    g.server
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                );
                self.open_session(ctx, Target::Guest(g), None, name, false);
                self.link_input.clear();
            }
            None => self.toast("That doesn't look like a Farlink link (https://.../g/...)"),
        }
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        if let Some(r) = take_job(&mut self.job_overview) {
            match r {
                Ok(o) => {
                    if self.selected.is_none() {
                        self.selected = o.machines.first().map(|m| m.machine.id.clone());
                    }
                    // Names changed elsewhere (web page, another app) show up in open windows too.
                    for s in &mut self.sessions {
                        let Some(m) = o
                            .machines
                            .iter()
                            .find(|m| Some(&m.machine.id) == s.machine_id.as_ref())
                        else {
                            continue;
                        };
                        if s.name != m.machine.name {
                            s.name = m.machine.name.clone();
                            let shared = s.handle.shared.lock().unwrap();
                            for mon in &shared.monitors {
                                if let Some(b) = s.builders.get_mut(&mon.index) {
                                    *b = b.clone().with_title(format!(
                                        "{} - Screen {} ({}x{})",
                                        s.name,
                                        mon.index + 1,
                                        mon.width,
                                        mon.height
                                    ));
                                }
                            }
                        }
                    }
                    self.note_located(&o);
                    // Tags removed elsewhere leave the filter.
                    self.tag_filter
                        .retain(|id, _| o.tags.iter().any(|t| t.id == *id));
                    self.overview = Some(o);
                    self.overview_err = None;
                }
                Err(e) => {
                    if e.contains("signed out") || e.contains("Wrong password") {
                        self.cfg.admin_token = None;
                        self.save_cfg();
                    }
                    self.overview_err = Some(e);
                }
            }
        }
        if let Some(r) = take_job(&mut self.job_login) {
            match r {
                Ok(token) => {
                    self.cfg.admin_token = Some(token);
                    self.cfg.signed_in_now();
                    self.password_input.clear();
                    self.save_cfg();
                    self.overview_err = None;
                    self.refresh(ctx);
                }
                Err(e) => self.overview_err = Some(e),
            }
        }
        if let Some(r) = take_job(&mut self.job_grant) {
            match r {
                Ok(url) => {
                    self.grant.result = Some(url);
                    self.refresh(ctx);
                }
                Err(e) => self.toast(e),
            }
        }
        if let Some(r) = take_job(&mut self.job_rename) {
            match r {
                Ok(()) => self.toast("Computer renamed"),
                Err(e) => self.toast(format!("Rename failed: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_notes) {
            match r {
                Ok(()) => self.toast("Notes saved"),
                Err(e) => self.toast(format!("Saving notes failed: {e}")),
            }
            self.refresh(ctx);
        }
        let mut tag_done = Vec::new();
        self.job_tags.retain(|j| match j.lock().unwrap().take() {
            Some(r) => {
                tag_done.push(r);
                false
            }
            None => true,
        });
        for r in &tag_done {
            match r {
                Ok(text) if !text.is_empty() => self.toast(text.clone()),
                Ok(_) => {}
                Err(e) => self.toast(format!("Changing tags failed: {e}")),
            }
        }
        if !tag_done.is_empty() {
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_update) {
            match r {
                Ok(text) => self.toast(text),
                Err(e) => self.toast(format!("Update failed: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_power) {
            match r {
                Ok((name, PowerAction::Restart)) => self.toast(format!(
                    "{name} is restarting: it should be back online in a few minutes"
                )),
                Ok((name, PowerAction::Shutdown)) => self.toast(format!("{name} is shutting down")),
                Err(e) => self.toast(format!("Not done: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_uninstall) {
            match r {
                Ok(name) => self.toast(format!(
                    "The Farlink host is being removed from {name}; it is no longer in the list"
                )),
                Err(e) => self.toast(format!("Not uninstalled: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some((id, job)) = self.job_ups_test.take() {
            let mut slot = Some(job);
            match take_job(&mut slot) {
                Some(r) => {
                    let ok = r.is_ok();
                    self.ups_note = Some(UpsTestNote {
                        machine_id: id,
                        at: Instant::now(),
                        text: match r {
                            Ok(()) => "Started: the result shows here within a minute".into(),
                            Err(e) => e,
                        },
                        ok,
                    });
                    self.refresh(ctx);
                }
                None => self.job_ups_test = slot.map(|j| (id, j)),
            }
        }
        if let Some(r) = take_job(&mut self.job_wake) {
            match r {
                Ok((name, via)) => self.toast(format!(
                    "Waking {name} via {}: it should come online within a minute",
                    via.join(", ")
                )),
                Err(e) => self.toast(format!("Can't wake it: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_access) {
            match r {
                Ok((id, name, hours, until)) => {
                    if let Some(u) = self
                        .overview
                        .as_mut()
                        .and_then(|o| o.users.iter_mut().find(|u| u.id == id))
                    {
                        u.access_until = until;
                        u.access_asked = 0;
                    }
                    self.toast(if hours > 0 {
                        format!("{name} can use their computers until {}", clock_at(until))
                    } else {
                        format!("{name} has no access now")
                    });
                }
                Err(e) => self.toast(format!("Can't change the access: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_ask) {
            match r {
                Ok(at) => {
                    if let Some(o) = self.overview.as_mut() {
                        o.access_asked = at;
                    }
                    self.toast("Asked. Your computers appear as soon as an administrator lets you in");
                }
                Err(e) => self.toast(format!("Can't ask: {e}")),
            }
            self.refresh(ctx);
        }
        if let Some(r) = take_job(&mut self.job_locate) {
            match r {
                Ok(on) => {
                    if let Some(o) = self.overview.as_mut() {
                        o.locate = on;
                    }
                    if !on {
                        self.located_until.clear();
                    }
                    self.toast(if on {
                        "Locate is on: Windows computers show the icon; a click there highlights the computer here"
                    } else {
                        "Locate is off: the icon is gone from every computer"
                    });
                }
                Err(e) => self.toast(format!("Locate: {e}")),
            }
        }
        if let Some(r) = take_job(&mut self.job_save_shot) {
            match r {
                Ok(path) => self.toast(format!("Screenshot saved: {}", path.display())),
                Err(e) => self.toast(format!("Screenshot failed: {e}")),
            }
        }
        if let Some(r) = take_job(&mut self.job_revoke) {
            match r {
                Ok(()) => self.toast("Access withdrawn, open sessions were ended"),
                Err(e) => self.toast(e),
            }
            self.refresh(ctx);
        }
    }

    /// Drop the current preview, keeping its pictures in [`Self::preview_memory`].
    fn remember_preview(&mut self) {
        let Some(p) = self.preview.take() else { return };
        // Only a fully loaded preview replaces the one remembered before.
        if p.screens.is_empty() || !p.screens.iter().all(|i| p.textures.contains_key(i)) {
            return;
        }
        if self.preview_memory.len() >= PREVIEW_MEMORY
            && !self.preview_memory.contains_key(&p.machine_id)
            && let Some(k) = self.preview_memory.keys().next().cloned()
        {
            self.preview_memory.remove(&k);
        }
        self.preview_memory.insert(p.machine_id, p.textures);
    }

    /// Keep the pictures of the selected computer fresh: one request every
    /// [`PREVIEW_EVERY`] while it is online and not already open (an open
    /// session shows live pictures instead).
    fn preview_step(&mut self, ctx: &egui::Context) {
        if let Some(r) = take_job(&mut self.job_preview)
            && let Some(p) = self.preview.as_mut()
        {
            p.fetched = Some(Instant::now());
            match r {
                Ok((id, taken, frames)) if id == p.machine_id => {
                    p.error = None;
                    p.taken = taken;
                    p.textures.retain(|i, _| frames.iter().any(|(j, _)| j == i));
                    p.frames.clear();
                    for (i, f) in frames {
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [f.width as usize, f.height as usize],
                            &f.rgba,
                        );
                        p.frames.insert(i, Arc::new(f));
                        match p.textures.get_mut(&i) {
                            Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                            None => {
                                let t = ctx.load_texture(
                                    format!("preview{i}"),
                                    img,
                                    egui::TextureOptions::LINEAR,
                                );
                                p.textures.insert(i, t);
                            }
                        }
                    }
                }
                Ok(_) => p.fetched = None, // answer for a computer no longer selected
                Err(e) => p.error = Some(e),
            }
        }
        let wanted = self
            .overview
            .as_ref()
            .and_then(|o| {
                o.machines
                    .iter()
                    .find(|m| Some(&m.machine.id) == self.selected.as_ref())
            })
            .filter(|m| m.online && (self.signed_in() || self.demo))
            // The Users and Settings tabs show no screens.
            .filter(|_| self.list_tab == ListTab::Computers)
            .filter(|m| {
                !self
                    .sessions
                    .iter()
                    .any(|s| s.machine_id.as_ref() == Some(&m.machine.id) && s.shell.is_none())
            })
            .map(|m| (m.machine.id.clone(), m.machine.monitors.clone()));
        let Some((id, monitors)) = wanted else {
            self.remember_preview();
            return;
        };
        if self.preview.as_ref().is_none_or(|p| p.machine_id != id) {
            self.remember_preview();
            self.preview = Some(PreviewState {
                machine_id: id.clone(),
                fetched: None,
                taken: 0,
                textures: HashMap::new(),
                frames: HashMap::new(),
                error: None,
                screens: monitors.iter().map(|m| m.index).collect(),
            });
        }
        let p = self.preview.as_ref().unwrap();
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        let due = p.fetched.is_none_or(|t| t.elapsed() >= PREVIEW_EVERY);
        if self.job_preview.is_none() && due && !minimized && !self.hidden && app_in_use(ctx) {
            if self.demo {
                let tick = (now_secs() / 5) as u32;
                self.job_preview = Some(spawn_job(ctx, move || {
                    let p = demo_preview(&monitors, tick);
                    Ok((id, p.taken, decode_preview(&p)))
                }));
            } else if let Some(api) = self.api() {
                self.job_preview = Some(spawn_job(ctx, move || {
                    let p = api.preview(&id)?;
                    Ok((id, p.taken, decode_preview(&p)))
                }));
            }
        }
        // Not in the background: the focus coming back draws a frame anyway.
        if let Some(t) = p.fetched
            && app_in_use(ctx)
        {
            ctx.request_repaint_after(
                PREVIEW_EVERY
                    .saturating_sub(t.elapsed())
                    .max(Duration::from_millis(100)),
            );
        }
    }

    // -------------------------------------------------------------- top bar

    /// Where and as whom this app is signed in, and "Sign out": the right end
    /// of the status bar (call inside a right-to-left layout).
    fn account_status(&mut self, ui: &mut egui::Ui) {
        if self.demo {
            if !self.opts.demo
                && self.opts.screenshot.is_none()
                && bar_text(ui, "Leave demo", ACCENT, false, Sense::click()).clicked()
            {
                self.demo = false;
                self.overview = None;
                self.selected = None;
            }
            status_text(ui, AMBER, "Sample computers (demo)");
            return;
        }
        if !self.signed_in() {
            if !self.cfg.accounts.is_empty() {
                self.account_menu(ui);
            }
            status_text(ui, MUTED, "Not signed in");
            return;
        }
        self.account_menu(ui);
        let server = self
            .cfg
            .server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let who = self
            .overview
            .as_ref()
            .map(|o| o.user_name.clone())
            .unwrap_or_default();
        // Users are not technical people: who they are, nothing about the relay.
        if self.overview.as_ref().is_some_and(|o| o.role != "admin") {
            let dot = if self.overview_err.is_some() {
                DANGER
            } else {
                OK
            };
            let resp = status_text(ui, dot, &format!("Signed in as {who}"));
            match &self.overview_err {
                Some(_) => resp.on_hover_text(
                    "Can't reach the Farlink server right now. Check the internet connection.",
                ),
                None => resp.on_hover_text(format!("Farlink server: {server}")),
            };
            return;
        }
        let version = self
            .overview
            .as_ref()
            .map(|o| format!(" {}", o.server_version))
            .unwrap_or_default();
        let text = if who.is_empty() {
            format!("{server}{version}")
        } else {
            format!("{server}{version} · {who}")
        };
        // Hover: the relay's version and updates; amber when something needs a look.
        let (tip, warn) = self
            .overview
            .as_ref()
            .map(relay_details)
            .unwrap_or_default();
        let dot = if self.overview_err.is_some() {
            DANGER
        } else if warn {
            AMBER
        } else {
            OK
        };
        let resp = status_text(ui, dot, &text);
        match &self.overview_err {
            Some(e) => resp.on_hover_text(format!("{}: {e}", self.cfg.server_url)),
            None if !tip.is_empty() => resp.on_hover_text(tip),
            None => resp,
        };
    }

    /// "Account ▾" in the status bar: the remembered sign-ins to switch to,
    /// "Add account…" and "Sign out".
    fn account_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let button = bar_text(ui, "Account", ACCENT, true, Sense::click());
        let mut action = None;
        egui::Popup::menu(&button).show(|ui| {
            if self.signed_in() {
                let (display, admin) = self.current_who();
                let cur = self.cfg.current_account(&display, admin).map(|a| a.label()).unwrap_or_default();
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::hover());
                    paint_check(ui.painter(), r.shrink(1.5), ui.visuals().strong_text_color());
                    ui.label(RichText::new(cur).strong());
                });
            }
            for (i, a) in self.cfg.accounts.iter().enumerate() {
                let kind = if a.admin { "administrator" } else { "simple view" };
                if ui.button(a.label()).on_hover_text(format!("Switch to this account ({kind})")).clicked() {
                    action = Some(AccountAction::Switch(i));
                    ui.close();
                }
            }
            ui.separator();
            if ui.button("Add account…").on_hover_text("Sign in to another server, or as someone else; this account stays one click away").clicked() {
                action = Some(AccountAction::Add);
                ui.close();
            }
            if self.signed_in() && ui.button("Sign out").clicked() {
                action = Some(AccountAction::SignOut);
                ui.close();
            }
        });
        match action {
            Some(AccountAction::Switch(i)) => self.switch_account(&ctx, i),
            Some(AccountAction::Add) => self.add_account(),
            Some(AccountAction::SignOut) => self.sign_out(),
            None => {}
        }
    }

    /// "Farlink x.y.z · up to date · Check for updates" in the bottom bar.
    /// The app's own update state, first in the status bar.
    fn update_status(&mut self, ui: &mut egui::Ui) {
        if !self.updater.started() {
            return;
        }
        // Only the first piece goes without the "·" in front.
        let mut first = true;
        let mut dot = |t: String| {
            if std::mem::take(&mut first) {
                t.trim_start_matches("· ").to_string()
            } else {
                t
            }
        };
        let st = self.updater.status();
        let label =
            |ui: &mut egui::Ui, t: String, c: Color32| bar_text(ui, &t, c, false, Sense::hover());
        let link = |ui: &mut egui::Ui, t: &str| bar_text(ui, t, ACCENT, false, Sense::click());
        if st.checking {
            label(ui, dot("· checking for updates...".into()), MUTED);
        } else if let Some(v) = &st.installed {
            label(ui, dot(format!("· updated to {v}")), ACCENT);
            let tip = "Close Farlink and start the new version now.\nIt also restarts by itself when no connection is open \
                       and Farlink is in the tray or not used for 10 minutes.";
            if link(ui, "Restart").on_hover_text(tip).clicked() {
                restart_app(ui.ctx(), false);
            }
        } else {
            if !st.text.is_empty() {
                label(
                    ui,
                    dot(format!("· {}", st.text)),
                    if st.error { AMBER } else { MUTED },
                );
            }
            let tip = match st.last_check {
                Some(t) => format!(
                    "Last checked {} ago; checks every hour by itself",
                    human_duration(t.elapsed().as_secs())
                ),
                None => "Checks every hour by itself".into(),
            };
            if link(ui, "Check for updates").on_hover_text(tip).clicked() {
                self.updater.check_now();
            }
        }
    }

    // -------------------------------------------------------------- settings

    /// The Settings tab: its sections (one so far, always the open one).
    fn settings_list(&mut self, ui: &mut egui::Ui) {
        settings_row(ui, "Claude Desktop", "Let Claude use your computers");
    }

    /// Claude Desktop on this computer. The sample computers never look at
    /// (or change) the real one's settings.
    fn claude_state(&mut self) -> crate::claude_desktop::State {
        use crate::claude_desktop::{self as cd, State};
        if self.demo && self.claude_folders.is_none() {
            return State::NotConnected;
        }
        match self.claude {
            Some((s, at)) if at.elapsed() < Duration::from_secs(10) => s,
            _ => {
                let s = cd::state(&self.claude_folders.clone().unwrap_or_else(cd::folders));
                self.claude = Some((s, Instant::now()));
                s
            }
        }
    }

    /// Settings → Claude Desktop: where it stands on this computer, and the
    /// button that adds `farlink mcp` to its settings (`claude_desktop`).
    fn claude_desktop_card(&mut self, ui: &mut egui::Ui) {
        use crate::claude_desktop::State;
        let state = self.claude_state();
        let mut connect = false;
        ui.label(RichText::new("Claude Desktop").size(24.0).strong());
        ui.add_space(12.0);
        card(ui, f32::INFINITY, |ui| {
            ui.label(
                "Let Claude Desktop use your computers through Farlink, as the account \
                 signed in here: list them, look at screens, click and type, move files.",
            );
            ui.add_space(10.0);
            match state {
                State::NotInstalled => {
                    ui.label(RichText::new("Claude Desktop isn't installed on this computer.").color(AMBER));
                    ui.add_space(4.0);
                    ui.hyperlink_to("Get Claude Desktop", CLAUDE_DOWNLOAD);
                }
                State::NotConnected => {
                    connect = primary_button(ui, "Connect to Claude Desktop").clicked();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Adds Farlink to Claude Desktop's settings; restart Claude Desktop afterwards.")
                            .color(MUTED),
                    );
                }
                State::Connected => {
                    ui.label(RichText::new("Connected").color(OK).strong());
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Farlink's tools missing in Claude? Quit and start Claude Desktop again.")
                            .color(MUTED),
                    );
                }
            }
        });
        if connect {
            self.connect_claude_desktop();
        }
    }

    fn connect_claude_desktop(&mut self) {
        use crate::claude_desktop as cd;
        if self.demo && self.claude_folders.is_none() {
            self.toast("Sample computers: Claude Desktop is left as it is");
            return;
        }
        let folders = self.claude_folders.clone().unwrap_or_else(cd::folders);
        let result = app_exe()
            .map_err(anyhow::Error::from)
            .and_then(|exe| cd::connect(&folders, &exe));
        self.claude = None;
        match result {
            Ok(_) => self.toast(
                "Farlink added to Claude Desktop. Quit and start Claude Desktop again to see its tools",
            ),
            Err(e) => self.toast(format!("Couldn't connect Claude Desktop: {e:#}")),
        }
    }

    // -------------------------------------------------------------- bottom

    /// The status bar: app updates, relay, account. Open connections are
    /// not listed here; their screen windows have the controls.
    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status")
            .exact_size(36.0)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 4))
                    .stroke(Stroke::new(1.0, LINE)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    self.update_status(ui);
                    if self
                        .toast
                        .as_ref()
                        .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(5))
                    {
                        self.toast = None;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        self.account_status(ui);
                        if let Some((t, _)) = &self.toast {
                            ui.add_space(12.0);
                            bar_text(ui, &t.clone(), AMBER, false, Sense::hover());
                        }
                    });
                });
            });
    }

    // -------------------------------------------------------------- machine list

    fn machine_list(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("machines")
            .exact_size(450.0)
            .frame(egui::Frame::new().fill(PANEL).inner_margin(Margin::same(12)).stroke(Stroke::new(1.0, LINE)))
            .show(ui, |ui| {
                let admin = self.overview.as_ref().is_some_and(|o| o.role == "admin");
                if !admin {
                    self.list_tab = ListTab::Computers;
                } else {
                    self.list_tabs(ui);
                    ui.add_space(8.0);
                    if self.list_tab == ListTab::Users {
                        self.users_list(ui);
                        return;
                    }
                    if self.list_tab == ListTab::Settings {
                        self.settings_list(ui);
                        return;
                    }
                }
                if self.overview.as_ref().is_some_and(Overview::needs_access) {
                    self.no_access_ui(ui);
                    return;
                }
                // A short list needs no search box and no count.
                let few = self.overview.as_ref().is_some_and(|o| o.machines.len() < FEW_COMPUTERS);
                if few {
                    self.search.clear();
                } else {
                // Room on the right for the × that clears the search (only while there is text).
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search computers")
                        .margin(Margin { left: 8, right: 26, top: 6, bottom: 6 })
                        .desired_width(f32::INFINITY),
                );
                if !self.search.is_empty() {
                    let r = edit.rect;
                    let hit = Rect::from_center_size(Pos2::new(r.right() - 13.0, r.center().y), Vec2::splat(20.0));
                    let x = ui.interact(hit, ui.scope_id().with("clear-search"), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Clear the search");
                    paint_cross(ui.painter(), Rect::from_center_size(hit.center(), Vec2::splat(9.0)), if x.hovered() { TEXT } else { MUTED });
                    if x.clicked() {
                        self.search.clear();
                    }
                }
                ui.add_space(6.0);
                }
                let Some(ov) = &self.overview else {
                    ui.add_space(20.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(RichText::new("Loading computers...").color(MUTED));
                    });
                    return;
                };
                let q = self.search.to_lowercase();
                let is_admin = ov.role == "admin";
                if !is_admin && ov.access_until > 0 {
                    ui.label(
                        RichText::new(format!(
                            "You can use your computers until {} ({} left)",
                            clock_at(ov.access_until),
                            time_left(ov.access_until.saturating_sub(ov.now))
                        ))
                        .color(MUTED),
                    );
                    ui.add_space(4.0);
                }
                // Tag filter: click tags to show only computers with all of them,
                // right-click to leave out computers with them.
                let mut open_tags = false;
                if is_admin {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                        let count = |f: fn(&MachineView) -> bool| {
                            let n = ov.machines.iter().filter(|m| f(m)).count();
                            format!("{n} computer{}", if n == 1 { "" } else { "s" })
                        };
                        let busy = Tag { id: String::new(), name: "In use".into(), color: "green".into() };
                        let pick = self.state_filter.in_use;
                        let hint = format!(
                            "{} · {}",
                            count(in_use),
                            state_hint(pick, "someone is connected to (controls or watches, MCP included)", "nobody is connected to")
                        );
                        let r = tag_button(ui, &busy, pick).on_hover_text(hint);
                        if r.clicked() {
                            pick_state(&mut self.state_filter.in_use, TagPick::With);
                        } else if r.secondary_clicked() {
                            pick_state(&mut self.state_filter.in_use, TagPick::Without);
                        }
                        let warnings = Tag { id: String::new(), name: "Warnings".into(), color: "amber".into() };
                        let pick = self.state_filter.warnings;
                        let hint = format!(
                            "{} · {}",
                            count(has_warning),
                            state_hint(pick, "with a yellow or red mark (disk, UPS, host update)", "without one")
                        );
                        let r = tag_button(ui, &warnings, pick).on_hover_text(hint);
                        if r.clicked() {
                            pick_state(&mut self.state_filter.warnings, TagPick::With);
                        } else if r.secondary_clicked() {
                            pick_state(&mut self.state_filter.warnings, TagPick::Without);
                        }
                        if self.state_filter.ups.is_some() || ov.machines.iter().any(has_ups) {
                            let ups = Tag { id: String::new(), name: "UPS".into(), color: "teal".into() };
                            let pick = self.state_filter.ups;
                            let hint = format!("{} · {}", count(has_ups), state_hint(pick, "with a UPS", "without a UPS"));
                            let r = tag_button(ui, &ups, pick).on_hover_text(hint);
                            if r.clicked() {
                                pick_state(&mut self.state_filter.ups, TagPick::With);
                            } else if r.secondary_clicked() {
                                pick_state(&mut self.state_filter.ups, TagPick::Without);
                            }
                        }
                        if !ov.tags.is_empty() {
                            ui.label(RichText::new("|").size(12.0).color(MUTED.gamma_multiply(0.6)));
                        }
                        for t in &ov.tags {
                            let pick = self.tag_filter.get(&t.id).copied();
                            let n = ov.machines.iter().filter(|m| m.machine.tags.contains(&t.id)).count();
                            let hint = format!("{n} computer{} · {}", if n == 1 { "" } else { "s" }, tag_hint(pick));
                            let r = tag_button(ui, t, pick).on_hover_text(hint);
                            if r.clicked() {
                                pick_tag(&mut self.tag_filter, &t.id, TagPick::With);
                            } else if r.secondary_clicked() {
                                pick_tag(&mut self.tag_filter, &t.id, TagPick::Without);
                            }
                        }
                        if (!self.tag_filter.is_empty() || !self.state_filter.is_empty())
                            && ui.add(egui::Link::new(RichText::new("Clear").size(12.0).color(MUTED))).clicked()
                        {
                            self.tag_filter.clear();
                            self.state_filter = StateFilter::default();
                        }
                        let text = if ov.tags.is_empty() { "+ Tags" } else { "Edit tags" };
                        open_tags = ui
                            .add(egui::Link::new(RichText::new(text).size(12.0).color(MUTED)))
                            .on_hover_text("Make tags with your own names and colours, then put them on computers from their right-click menu")
                            .clicked();
                    });
                    ui.add_space(2.0);
                }
                let tag_filter = &self.tag_filter;
                let state_filter = self.state_filter;
                let shown = ov.machines.iter().filter(|m| matches_search(m, &q) && matches_tags(m, tag_filter) && state_filter.matches(m)).count();
                let online = ov.machines.iter().filter(|m| m.online).count();
                let mut locate_to = None;
                let mut sort_activity = self.cfg.sort_by_activity;
                if !few || ov.role == "admin" {
                ui.horizontal(|ui| {
                    let count = if shown == ov.machines.len() {
                        format!("{online} ONLINE OF {}", ov.machines.len())
                    } else {
                        format!("{shown} SHOWN · {online} ONLINE OF {}", ov.machines.len())
                    };
                    if !few {
                        ui.label(RichText::new(count).size(11.0).color(MUTED));
                    }
                    if ov.role == "admin" {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let mut on = ov.locate;
                            let text = RichText::new("Locate").size(12.0).color(if on { LOCATE } else { MUTED });
                            let resp = ui.add_enabled(self.job_locate.is_none(), egui::Checkbox::new(&mut on, text)).on_hover_text(
                                "Show a Locate icon in the tray of every Windows computer. When someone clicks it, \
                                 their computer is highlighted here for 30 seconds, so you can find the one they are using.",
                            );
                            if resp.changed() {
                                locate_to = Some(on);
                            }
                            let text = RichText::new("Sort by activity").size(12.0).color(if sort_activity { ACTIVITY } else { MUTED });
                            ui.checkbox(&mut sort_activity, text).on_hover_text(
                                "Busiest computers first: how far the mouse moved and how many keys were pressed \
                                 in the last 5 minutes by the person at the computer (not through Farlink). \
                                 The square behind each system icon shows it too: black = nobody, red = very busy.",
                            );
                        });
                    }
                });
                }
                // Helpers behind the published version that can be updated right now.
                let outdated = ov.machines.iter().filter(|m| m.online && !m.up_to_date && !m.updating).count();
                let mut update_all = false;
                if ov.role == "admin" && outdated > 0 {
                    let text = format!("{outdated} host{} out of date · Update all", if outdated == 1 { " is" } else { "s are" });
                    update_all = ui
                        .add_enabled(self.job_update.is_none(), egui::Link::new(RichText::new(text).size(12.0).color(AMBER)))
                        .on_hover_text(format!("Install {} on every connected computer with an older Farlink host", ov.release_version.as_deref().unwrap_or("?")))
                        .clicked();
                }
                ui.add_space(2.0);
                let mut clicked = None;
                let mut connect: Option<MachineSummary> = None;
                let mut rename_start: Option<(String, String)> = None;
                let mut notes_start: Option<NotesEdit> = None;
                let mut tag_op: Option<TagOp> = None;
                let mut new_tag_for: Option<String> = None;
                let mut wake: Option<(String, String)> = None;
                let can_rename = ov.role == "admin";
                let scroll_to = self.scroll_to.take();
                let mut any_located = false;
                let mut listed: Vec<&MachineView> = ov.machines.iter().filter(|m| matches_search(m, &q) && matches_tags(m, tag_filter) && state_filter.matches(m)).collect();
                sort_machines(&mut listed, sort_activity);
                let mut menu_open = false;
                let connected = sessions_by_machine(ov);
                let scrolled = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for m in listed {
                        let selected = self.selected.as_deref() == Some(m.machine.id.as_str());
                        let in_session = self.sessions.iter().any(|s| s.machine_id.as_deref() == Some(m.machine.id.as_str()));
                        let located = self.is_located(&m.machine.id);
                        any_located |= located;
                        let conn = connected.get(&m.machine.id).map_or(&[][..], Vec::as_slice);
                        let mut resp = machine_row(ui, m, &tags_of(&m.machine, &ov.tags), conn, selected, in_session, located, ov.now);
                        if scroll_to.as_deref() == Some(m.machine.id.as_str()) {
                            resp.scroll_to_me(Some(egui::Align::Center));
                        }
                        // Pointing at the system icon tells what its colour means.
                        let icon = Rect::from_min_size(resp.rect.min + Vec2::new(10.0, 11.0), Vec2::splat(32.0));
                        if let Some(a) = m.activity.filter(|_| m.online)
                            && resp.hover_pos().is_some_and(|p| icon.contains(p))
                        {
                            resp = resp.on_hover_text(a.describe());
                        }
                        if located {
                            resp = resp.on_hover_text("The person at this computer just clicked its Locate icon");
                        }
                        if !m.up_to_date {
                            let state = if m.updating { "updating" } else if m.update_error.is_some() { "update failed" } else { "out of date" };
                            resp = resp.on_hover_text(format!("Host {}: {state}", m.machine.version));
                        }
                        if resp.clicked() {
                            clicked = Some(m.machine.id.clone());
                        }
                        // Double click: connect with control, as the "Control" button does.
                        if resp.double_clicked() && m.online && !in_session {
                            connect = Some(m.machine.clone());
                        }
                        // Right click: wake up; rename, notes and tags (administrator only, as on the server).
                        menu_open |= resp.context_menu_opened();
                        if m.can_wake || can_rename {
                        resp.context_menu(|ui| {
                            if m.can_wake {
                                let text = if m.waking { "Wake up again" } else { "Wake up" };
                                if ui.button(text).on_hover_text(WAKE_HINT).clicked() {
                                    wake = Some((m.machine.id.clone(), m.machine.name.clone()));
                                    ui.close();
                                }
                            }
                            if can_rename {
                                if m.can_wake {
                                    ui.separator();
                                }
                                if ui.button("Rename...").clicked() {
                                    rename_start = Some((m.machine.id.clone(), m.machine.name.clone()));
                                    ui.close();
                                }
                                if ui.button("Notes...").clicked() {
                                    notes_start = Some(NotesEdit {
                                        machine_id: m.machine.id.clone(),
                                        name: m.machine.name.clone(),
                                        text: m.machine.notes.clone(),
                                        saved: m.machine.notes.clone(),
                                    });
                                    ui.close();
                                }
                                ui.menu_button("Tags", |ui| {
                                    for t in &ov.tags {
                                        let mut on = m.machine.tags.contains(&t.id);
                                        let text = RichText::new(&t.name).color(tag_text(tag_color(t)));
                                        if ui.checkbox(&mut on, text).changed() {
                                            let mut tags: Vec<String> = m.machine.tags.iter().filter(|x| **x != t.id).cloned().collect();
                                            if on {
                                                tags.push(t.id.clone());
                                            }
                                            tag_op = Some(TagOp::Set { machine: m.machine.id.clone(), tags });
                                        }
                                    }
                                    if !ov.tags.is_empty() {
                                        ui.separator();
                                    }
                                    if ui.button("New tag...").clicked() {
                                        new_tag_for = Some(m.machine.id.clone());
                                        ui.close();
                                    }
                                });
                            }
                        });
                        }
                    }
                    if !ov.machines.is_empty() && shown == 0 {
                        ui.label(RichText::new("No computer matches the search and the picked filters.").color(MUTED));
                    }
                    if ov.machines.is_empty() {
                        ui.label(
                            RichText::new("No computers yet. Send the install link from the web admin to a computer to add it.")
                                .color(MUTED),
                        );
                    }
                });
                // A row's right-click menu would stay where it was while its row moves away.
                let offset = scrolled.state.clamped_offset().y;
                if menu_open && (offset - self.list_offset).abs() > 0.5 {
                    egui::Popup::close_all(ui.ctx());
                }
                self.list_offset = offset;
                if let Some(id) = clicked {
                    if self.selected.as_ref() != Some(&id) {
                        self.grant = GrantForm::default();
                    }
                    self.selected = Some(id);
                }
                if notes_start.is_some() {
                    self.notes_edit = notes_start;
                }
                if open_tags || new_tag_for.is_some() {
                    self.tags_edit = Some(TagsEdit::new(new_tag_for));
                }
                if let Some(m) = connect {
                    self.connect_machine(ui.ctx(), &m, false);
                }
                if let Some((id, name)) = wake {
                    self.start_wake(ui.ctx(), &id, &name);
                }
                if let Some((id, name)) = rename_start {
                    self.renaming = Some(Renaming { machine_id: id, text: name, focus: true });
                }
                if update_all {
                    self.start_update(ui.ctx(), None);
                }
                if let Some(on) = locate_to {
                    self.start_locate(ui.ctx(), on);
                }
                if sort_activity != self.cfg.sort_by_activity {
                    self.cfg.sort_by_activity = sort_activity;
                    self.save_cfg();
                }
                if let Some(op) = tag_op {
                    self.start_tag_op(ui.ctx(), op);
                }
                if any_located {
                    // The highlight pulses, and goes when its time is up.
                    animate(ui.ctx(), Duration::from_millis(50));
                }
            });
    }

    /// Helper version vs. the published one, with "Update now" for the administrator.
    fn helper_update_row(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, mv: &MachineView) {
        let Some(ov) = &self.overview else { return };
        let Some(release) = ov.release_version.clone() else {
            return;
        };
        let is_admin = ov.role == "admin";
        let m = &mv.machine;
        // Helpers are the administrators' business.
        if !is_admin || m.version == release {
            return;
        }
        ui.horizontal(|ui| {
            if mv.updating {
                ui.add(egui::Spinner::new().size(12.0));
                ui.label(RichText::new(format!("Updating the host to {release}...")).color(ACCENT));
            } else if let Some(e) = &mv.update_error {
                ui.label(RichText::new(format!("Update to {release} failed: {e}")).color(DANGER));
            } else if !mv.up_to_date {
                ui.label(RichText::new(format!("Host {} is older than the published {release}", m.version)).color(AMBER));
            } else {
                ui.label(RichText::new(format!("Host {} is newer than the published {release}", m.version)).color(MUTED));
            }
            if is_admin && mv.online && !mv.updating {
                let text = if mv.update_error.is_some() { "Try again" } else { "Update now" };
                let button = ui
                    .add_enabled(self.job_update.is_none(), egui::Button::new(text).small())
                    .on_hover_text(format!("Install {release} on this computer now; the host restarts (open sessions reconnect)"));
                if button.clicked() {
                    self.start_update(ctx, Some(m.id.clone()));
                }
            }
        });
    }

    /// Ask the server to update one helper (`Some(id)`) or every outdated one.
    fn start_update(&mut self, ctx: &egui::Context, machine_id: Option<String>) {
        if self.demo {
            self.toast("Sample computers can't be updated");
            return;
        }
        let Some(api) = self.api() else { return };
        self.job_update = Some(spawn_job(ctx, move || match machine_id {
            Some(id) => api
                .update_machine(&id)
                .map(|v| format!("Updating to {v}; the host restarts in a moment")),
            None => api.update_all().map(|n| match n {
                0 => "Every connected host is up to date".to_string(),
                1 => "Updating 1 computer".to_string(),
                n => format!("Updating {n} computers"),
            }),
        }));
    }

    /// The "Rename computer" dialog.
    /// Asks before restarting / shutting down a computer; only "Restart now"
    /// / "Shut down now" sends the order.
    fn power_dialog(&mut self, ctx: &egui::Context) {
        let Some(ask) = self.power_ask.as_ref() else {
            return;
        };
        let (title, go, effect) = match ask.action {
            PowerAction::Restart => (
                "Restart",
                "Restart now",
                "It restarts at once and comes back online by itself in a few minutes.",
            ),
            PowerAction::Shutdown => (
                "Shut down",
                "Shut down now",
                "It stays off until someone switches it on (or \"Wake up\" works for it).",
            ),
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("farlink-power")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(RichText::new(format!("{title} {}?", ask.name)).size(17.0).strong());
            ui.add_space(4.0);
            ui.label(effect);
            ui.label(
                RichText::new("Open programs are closed without asking: anything not saved there is lost. Every connection to it ends.")
                    .color(AMBER),
            );
            if let Some(u) = &ask.user {
                ui.label(RichText::new(format!("Signed in there: {u}")).color(MUTED));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let b = egui::Button::new(RichText::new(go).strong().color(Color32::from_rgb(40, 8, 8))).fill(DANGER);
                if ui.add(b).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if confirm {
            let Some(ask) = self.power_ask.take() else {
                return;
            };
            if self.demo {
                self.toast(format!(
                    "{} would {} now (sample computers stay as they are)",
                    ask.name,
                    ask.action.name().replace("shutdown", "shut down")
                ));
                return;
            }
            let Some(api) = self.api() else { return };
            self.job_power = Some(spawn_job(ctx, move || {
                api.power(&ask.machine_id, ask.action)
                    .map(|()| (ask.name, ask.action))
            }));
        } else if cancel {
            self.power_ask = None;
        }
    }

    /// Asks before removing the Farlink host from a computer: only once the
    /// computer's name is typed does "Uninstall" send the order.
    fn uninstall_dialog(&mut self, ctx: &egui::Context) {
        let Some(ask) = self.uninstall_ask.as_mut() else {
            return;
        };
        let ready = crate::uninstall::confirmed(&ask.typed, &ask.name);
        let (mut confirm, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("farlink-uninstall")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new(format!("Uninstall the Farlink host from {}?", ask.name)).size(17.0).strong());
            ui.add_space(4.0);
            ui.label("Farlink is removed from this computer quietly, without a message to the person there. It disappears from your list and you can't reach it again unless Farlink is installed there anew.");
            ui.label(RichText::new("Every connection to it ends now.").color(AMBER));
            if let Some(u) = &ask.user {
                ui.label(RichText::new(format!("Signed in there: {u}")).color(MUTED));
            }
            ui.add_space(8.0);
            ui.label(format!("Type the computer's name to confirm: {}", ask.name));
            let edit = ui.add(egui::TextEdit::singleline(&mut ask.typed).desired_width(f32::INFINITY).hint_text(ask.name.as_str()));
            if ask.focus {
                edit.request_focus();
                ask.focus = false;
            }
            if ready && edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                confirm = true;
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let b = egui::Button::new(RichText::new("Uninstall").strong().color(Color32::from_rgb(40, 8, 8))).fill(DANGER);
                if ui.add_enabled(ready, b).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if confirm && ready {
            let Some(ask) = self.uninstall_ask.take() else {
                return;
            };
            if self.demo {
                self.toast(format!(
                    "The Farlink host would be removed from {} now (sample computers stay as they are)",
                    ask.name
                ));
                return;
            }
            let Some(api) = self.api() else { return };
            self.job_uninstall = Some(spawn_job(ctx, move || {
                api.uninstall(&ask.machine_id, &ask.typed)
                    .map(|()| ask.name)
            }));
        } else if cancel {
            self.uninstall_ask = None;
        }
    }

    fn ups_test_dialog(&mut self, ctx: &egui::Context) {
        let Some((_, name)) = self.ups_ask.as_ref() else {
            return;
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("farlink-ups-test")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(RichText::new(format!("Run the UPS self-test of {name}?")).size(17.0).strong());
            ui.add_space(4.0);
            ui.label("The UPS runs the computer on its battery for about 10 seconds, then tells whether the battery passed.");
            ui.label(
                RichText::new("A worn-out battery may not hold even that long: the computer could switch off, and anything not saved there would be lost.")
                    .color(AMBER),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new("Run self-test").strong())).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if confirm {
            let Some((id, name)) = self.ups_ask.take() else {
                return;
            };
            if self.demo {
                self.ups_note = Some(UpsTestNote {
                    machine_id: id,
                    at: Instant::now(),
                    text: format!(
                        "{name}'s UPS would test itself now (sample computers stay as they are)"
                    ),
                    ok: true,
                });
                return;
            }
            let Some(api) = self.api() else { return };
            let job = spawn_job(ctx, {
                let id = id.clone();
                move || api.ups_test(&id)
            });
            self.job_ups_test = Some((id, job));
            self.ups_note = None;
        } else if cancel {
            self.ups_ask = None;
        }
    }

    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(r) = self.renaming.as_mut() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique("rename-computer")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.label(RichText::new("Rename computer").size(17.0).strong());
            ui.label(
                RichText::new(
                    "The new name shows everywhere: web page, every app and temporary links.",
                )
                .color(MUTED),
            );
            ui.add_space(6.0);
            let edit = ui.add(egui::TextEdit::singleline(&mut r.text).desired_width(f32::INFINITY));
            if r.focus {
                edit.request_focus();
                r.focus = false;
            }
            let valid = crate::grants::valid_machine_name(&r.text);
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && valid {
                save = true;
            }
            if !valid {
                ui.label(
                    RichText::new("Use 1 to 80 characters.")
                        .color(DANGER)
                        .size(12.0),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        valid,
                        egui::Button::new(
                            RichText::new("Save")
                                .strong()
                                .color(Color32::from_rgb(6, 32, 25)),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    save = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if save {
            let Some(r) = self.renaming.take() else {
                return;
            };
            let name = r.text.trim().to_string();
            // Show the new name right away; the server confirms on the next refresh.
            if let Some(m) = self
                .overview
                .as_mut()
                .and_then(|o| o.machines.iter_mut().find(|m| m.machine.id == r.machine_id))
            {
                m.machine.name = name.clone();
            }
            for s in self
                .sessions
                .iter_mut()
                .filter(|s| s.machine_id.as_deref() == Some(r.machine_id.as_str()))
            {
                s.name = name.clone();
            }
            if !self.demo
                && let Some(api) = self.api()
            {
                let id = r.machine_id.clone();
                self.job_rename = Some(spawn_job(ctx, move || api.rename(&id, &name)));
            }
        } else if cancel {
            self.renaming = None;
        }
    }

    /// The "Tags" dialog: the tags with Edit / Delete, and a form that
    /// makes a new one or changes the one being edited (name + colour).
    fn tags_window(&mut self, ctx: &egui::Context) {
        let Some(e) = self.tags_edit.as_mut() else {
            return;
        };
        let Some(ov) = self.overview.as_ref() else {
            return;
        };
        let machine_name = e
            .for_machine
            .as_ref()
            .and_then(|id| ov.machines.iter().find(|m| m.machine.id == *id))
            .map(|m| m.machine.name.clone());
        let mut op: Option<TagOp> = None;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("farlink-tags")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new("Tags").size(17.0).strong());
            ui.label(
                RichText::new("Put tags on computers from their right-click menu; click tags above the list to show only those computers, right-click to hide them. Only administrators see them.")
                    .color(MUTED),
            );
            ui.add_space(8.0);
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                for t in &ov.tags {
                    ui.horizontal(|ui| {
                        tag_chip(ui, t);
                        let n = ov.machines.iter().filter(|m| m.machine.tags.contains(&t.id)).count();
                        ui.label(RichText::new(format!("{n} computer{}", if n == 1 { "" } else { "s" })).size(12.0).color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let sure = e.confirm_delete.as_deref() == Some(t.id.as_str());
                            let del = RichText::new(if sure { "Really delete" } else { "Delete" }).color(DANGER);
                            if ui.button(del).on_hover_text("Takes the tag off every computer").clicked() {
                                if sure {
                                    op = Some(TagOp::Delete { id: t.id.clone() });
                                    if e.editing.as_deref() == Some(t.id.as_str()) {
                                        *e = TagsEdit::new(None);
                                    }
                                } else {
                                    e.confirm_delete = Some(t.id.clone());
                                }
                            }
                            if ui.button("Edit").clicked() {
                                e.editing = Some(t.id.clone());
                                e.name = t.name.clone();
                                e.color = TAG_COLORS.iter().find(|(n, _)| *n == t.color).map_or(TAG_COLORS[0].0, |(n, _)| n);
                                e.focus = true;
                                e.confirm_delete = None;
                            }
                        });
                    });
                }
                if ov.tags.is_empty() {
                    ui.label(RichText::new("No tags yet.").color(MUTED));
                }
            });
            ui.separator();
            let editing = e.editing.as_ref().and_then(|id| ov.tags.iter().find(|t| t.id == *id));
            let title = match (editing, &machine_name) {
                (Some(t), _) => format!("Change \"{}\"", t.name),
                (None, Some(m)) => format!("New tag for {m}"),
                (None, None) => "New tag".into(),
            };
            ui.label(RichText::new(title).strong());
            let edit = ui.add(egui::TextEdit::singleline(&mut e.name).hint_text("Name, e.g. WoL").char_limit(crate::grants::MAX_TAG_NAME).desired_width(f32::INFINITY));
            if e.focus {
                edit.request_focus();
                e.focus = false;
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (name, [r, g, b]) in TAG_COLORS {
                    let c = Color32::from_rgb(r, g, b);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                    ui.painter().circle_filled(rect.center(), 10.0, c);
                    if e.color == name {
                        ui.painter().circle_stroke(rect.center(), 11.5, Stroke::new(2.0, TEXT));
                    } else if resp.hovered() {
                        ui.painter().circle_stroke(rect.center(), 11.5, Stroke::new(1.0, MUTED));
                    }
                    if resp.on_hover_text(name).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        e.color = name;
                    }
                }
            });
            let name = e.name.trim().to_string();
            let lower = name.to_lowercase();
            let taken = ov.tags.iter().any(|t| Some(&t.id) != e.editing.as_ref() && t.name.to_lowercase() == lower);
            if taken {
                ui.label(RichText::new("There is a tag with that name already.").color(DANGER).size(12.0));
            }
            let valid = !name.is_empty() && !taken;
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let label = if editing.is_some() { "Save" } else { "Add tag" };
                let b = egui::Button::new(RichText::new(label).strong().color(Color32::from_rgb(6, 32, 25))).fill(ACCENT);
                if (ui.add_enabled(valid, b).clicked() || (enter && valid)) && op.is_none() {
                    op = Some(match editing {
                        Some(t) => TagOp::Edit { id: t.id.clone(), name: name.clone(), color: e.color.to_string() },
                        None => TagOp::Create { name: name.clone(), color: e.color.to_string(), put_on: e.for_machine.take() },
                    });
                    let color = e.color;
                    *e = TagsEdit::new(None);
                    e.color = color;
                }
                if editing.is_some() && ui.button("Cancel").clicked() {
                    *e = TagsEdit::new(None);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
            });
        });
        if modal.should_close() {
            close = true;
        }
        if let Some(op) = op {
            self.start_tag_op(ctx, op);
        }
        if close {
            self.tags_edit = None;
        }
    }

    // -------------------------------------------------------------- central

    fn central(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(20)))
            .show(ui, |ui| {
                if !self.signed_in() && !self.demo {
                    self.login_card(ui);
                    return;
                }
                if self.list_tab == ListTab::Users {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.user_card(&ctx, ui));
                    return;
                }
                if self.list_tab == ListTab::Settings {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.claude_desktop_card(ui));
                    return;
                }
                if self.overview.as_ref().is_some_and(Overview::needs_access) {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Ask an administrator for access (on the left)")
                                .color(MUTED)
                                .size(16.0),
                        );
                    });
                    return;
                }
                let machine = self.overview.as_ref().and_then(|o| {
                    o.machines
                        .iter()
                        .find(|m| Some(&m.machine.id) == self.selected.as_ref())
                        .cloned()
                });
                let Some(m) = machine else {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Choose a computer on the left")
                                .color(MUTED)
                                .size(16.0),
                        );
                    });
                    return;
                };
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.machine_details(&ctx, ui, &m);
                    });
            });
    }

    fn login_card(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.vertical_centered(|ui| {
            ui.add_space(50.0);
            card(ui, 420.0, |ui| {
                ui.label(RichText::new("Connect to your Farlink server").size(20.0).strong());
                ui.label(RichText::new("The address of your server and your sign-in. Users see only the computers given to them.").color(MUTED));
                ui.add_space(10.0);
                ui.label(RichText::new("Server address").color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.server_input).hint_text("remote.example.com").desired_width(f32::INFINITY));
                ui.label(RichText::new("Your sign-in name (leave empty for the administrator)").color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.cfg.user_name).hint_text("e.g. anna").desired_width(f32::INFINITY));
                ui.label(RichText::new("Password").color(MUTED));
                let pw = ui.add(egui::TextEdit::singleline(&mut self.password_input).password(true).desired_width(f32::INFINITY));
                ui.add_space(8.0);
                let busy = self.job_login.is_some();
                let go = primary_button(ui, if busy { "Signing in..." } else { "Sign in" }).clicked()
                    || (pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if go && !busy {
                    let server = normalize_server_url(&self.server_input);
                    self.server_input = server.clone();
                    self.cfg.server_url = server.clone();
                    let pwd = self.password_input.clone();
                    let user = self.cfg.user_name.trim().to_lowercase();
                    self.job_login = Some(spawn_job(&ctx, move || Api::login(&server, &user, &pwd)));
                }
                if let Some(e) = &self.overview_err {
                    ui.label(RichText::new(e).color(DANGER));
                }
                if !self.cfg.accounts.is_empty() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.label(RichText::new("Or use an account signed in before:").color(MUTED));
                    let mut pick = None;
                    for (i, a) in self.cfg.accounts.iter().enumerate() {
                        if ui.link(a.label()).clicked() {
                            pick = Some(i);
                        }
                    }
                    if let Some(i) = pick {
                        self.switch_account(&ctx, i);
                    }
                }
                ui.add_space(12.0);
                ui.separator();
                ui.label(RichText::new("Got a temporary link? Paste it here:").color(MUTED));
                ui.horizontal(|ui| {
                    let resp = ui.add(egui::TextEdit::singleline(&mut self.link_input).hint_text("https://.../g/...").desired_width(300.0));
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Open link").clicked() || enter {
                        let l = self.link_input.clone();
                        self.open_link(&ctx, &l);
                    }
                });
                if ui.button("Try with sample computers").clicked() {
                    self.demo = true;
                    self.overview = Some(sample_overview());
                    self.selected = Some("demo-office".into());
                }
                if !self.cfg.recent_links.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Recent links").color(MUTED));
                    for l in self.cfg.recent_links.clone() {
                        if ui.link(&l).clicked() {
                            self.open_link(&ctx, &l);
                        }
                    }
                }
            });
        });
    }

    fn machine_details(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, mv: &MachineView) {
        let m = &mv.machine;
        ui.horizontal(|ui| {
            let glyph = os_glyph(ui, &m.os, 44.0, activity_fill(mv));
            if let Some(a) = mv.activity.filter(|_| mv.online) {
                glyph.on_hover_text(a.describe());
            }
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    // Click the name to copy it (handy to name the computer to
                    // an assistant using `farlink mcp`).
                    let name = ui
                        .add(
                            egui::Label::new(RichText::new(&m.name).size(24.0).strong())
                                .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::Copy)
                        .on_hover_text("Click to copy the name");
                    if name.clicked() {
                        ctx.copy_text(m.name.clone());
                        self.toast("Name copied");
                    }
                    // Same dot as in the list: green online, grey offline.
                    let (c, t) = if mv.online {
                        (OK, "Online")
                    } else if mv.asleep {
                        (Color32::from_rgb(89, 97, 109), "Asleep")
                    } else {
                        (Color32::from_rgb(89, 97, 109), "Offline")
                    };
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.5, c);
                    resp.on_hover_text(t);
                });
                let seen = if mv.online {
                    String::new()
                } else {
                    let now = self.overview.as_ref().map_or(now_secs(), |o| o.now);
                    let what = if mv.asleep {
                        "went to sleep"
                    } else {
                        "last seen"
                    };
                    format!(
                        " · {what} {} ago",
                        human_duration(now.saturating_sub(m.last_seen))
                    )
                };
                // Users see no hostname or helper version (the relay leaves them out).
                let helper = (!m.version.is_empty()).then(|| format!("host {}", m.version));
                // Only while online: an offline computer's last stats are gone anyway.
                let up = mv
                    .stats
                    .as_ref()
                    .filter(|_| mv.online)
                    .and_then(|s| s.uptime)
                    .map(uptime_text);
                let parts: Vec<&str> = [m.hostname.as_str(), m.os.as_str()]
                    .into_iter()
                    .chain(helper.as_deref())
                    .chain(up.as_deref())
                    .filter(|p| !p.is_empty())
                    .collect();
                ui.label(RichText::new(format!("{}{seen}", parts.join(" · "))).color(MUTED));
                if !mv.user_names.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Also for {}: they can reach it as well",
                            mv.user_names.join(", ")
                        ))
                        .color(AMBER),
                    );
                }
                // Who is connected right now (administrators: people get no list).
                if let Some(ov) = &self.overview
                    && let Some(list) = sessions_by_machine(ov).remove(&m.id)
                {
                    for s in &list {
                        let color = if s.mcp { MCP_COLOR } else { ACCENT };
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, color);
                            ui.label(RichText::new(session_line(s, ov.now)).color(color))
                                .on_hover_text(if s.direct {
                                    "Straight between the computers (peer-to-peer)"
                                } else {
                                    "Through the relay server"
                                });
                        });
                    }
                }
                self.helper_update_row(ctx, ui, mv);
            });
        });
        ui.add_space(12.0);
        // Wraps when the window is too narrow for every button.
        ui.horizontal_wrapped(|ui| {
            // Rows as tall as the buttons, so wrapped rows are evenly spaced.
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.spacing_mut().interact_size.y = 34.0;
            // An open connection to this computer: "Disconnect" + "To view only" /
            // "To control" + "Files" instead of the two connect buttons (the
            // screen windows' bar switches the mode too).
            if let Some(idx) = self.sessions.iter().position(|s| s.machine_id.as_deref() == Some(m.id.as_str()) && s.shell.is_none()) {
                let b = egui::Button::new(RichText::new("Disconnect").size(15.0).strong().color(Color32::from_rgb(40, 8, 8)))
                    .fill(DANGER)
                    .min_size(Vec2::new(130.0, 34.0));
                let disconnect = ui.add(b);
                let (view_only, locked) = {
                    let sh = self.sessions[idx].handle.shared.lock().unwrap();
                    (sh.view_only, sh.view_locked)
                };
                // Switch mode here too, without moving the mouse over the
                // remote screen (which would disturb it while controlling).
                let switch = (!locked).then(|| {
                    let (text, hint) = if view_only {
                        ("To control", "Take control of the mouse and keyboard on this computer")
                    } else {
                        ("To view only", "Only watch this computer (stops sending mouse and keyboard)")
                    };
                    ui.add(egui::Button::new(RichText::new(text).size(15.0)).min_size(Vec2::new(130.0, 34.0)))
                        .on_hover_text(hint)
                });
                let files = ui
                    .add(egui::Button::new(RichText::new("Files").size(15.0)).min_size(Vec2::new(100.0, 34.0)))
                    .on_hover_text(if view_only {
                        "Copy files to and from this computer (takes control: this connection only watches)"
                    } else {
                        "Copy files to and from this computer"
                    });
                if disconnect.clicked() {
                    self.sessions.remove(idx);
                    ctx.request_repaint();
                } else if switch.is_some_and(|r| r.clicked()) {
                    self.sessions[idx].handle.set_view_only(!view_only);
                    ctx.request_repaint();
                } else if files.clicked() {
                    let s = &mut self.sessions[idx];
                    if view_only {
                        // Files need control. The relay switches before it
                        // passes on the file requests sent after this.
                        s.handle.set_view_only(false);
                    }
                    s.open_files();
                    ctx.request_repaint();
                }
            } else {
                // Each button added straight into the wrapping row (no child
                // `add_enabled_ui`: a nested Ui wraps on its own and leaves
                // uneven gaps on narrow windows).
                if ui.add_enabled(mv.online, primary("Control")).clicked() {
                    self.connect_machine(ctx, m, false);
                }
                if ui.add_enabled(mv.online, egui::Button::new(RichText::new("View only").size(15.0)).min_size(Vec2::new(130.0, 34.0))).clicked() {
                    self.connect_machine(ctx, m, true);
                }
                if ui
                    .add_enabled(mv.online, egui::Button::new(RichText::new("Files").size(15.0)).min_size(Vec2::new(100.0, 34.0)))
                    .on_hover_text("Copy files to and from this computer without opening its screens")
                    .clicked()
                {
                    self.files_machine(ctx, m);
                }
            }
            let is_admin = self.overview.as_ref().is_none_or(|o| o.role == "admin");
            if is_admin
                && ui
                    .add_enabled(mv.online, egui::Button::new(RichText::new("Shell").size(15.0)).min_size(Vec2::new(100.0, 34.0)))
                    .on_hover_text("Run commands on this computer without opening its screens (each click opens another shell)")
                    .clicked()
            {
                self.shell_machine(ctx, m);
            }
            if is_admin
                && ui.add(egui::Button::new(RichText::new("Temporary link...").size(15.0)).min_size(Vec2::new(160.0, 34.0))).clicked()
            {
                self.grant.open = !self.grant.open;
                self.grant.result = None;
            }
            if is_admin {
                // One power button; Restart / Shut down in its menu (each asks first).
                let busy = self.job_power.is_some();
                let button = ui
                    .add_enabled(mv.online && !busy, egui::Button::new("").min_size(Vec2::new(44.0, 34.0)))
                    .on_hover_text("Restart or shut down this computer");
                let color = if button.enabled() {
                    ui.visuals().widgets.style(&button).fg_stroke.color
                } else {
                    ui.visuals().widgets.noninteractive.fg_stroke.color
                };
                paint_power(ui.painter(), Rect::from_center_size(button.rect.center(), Vec2::splat(18.0)), color);
                let mut chosen = None;
                egui::Popup::menu(&button).show(|ui| {
                    for (action, text, hint) in [
                        (PowerAction::Restart, "Restart...", "Restart this computer (asks first)"),
                        (PowerAction::Shutdown, "Shut down...", "Switch this computer off (asks first)"),
                    ] {
                        if ui.button(RichText::new(text).size(15.0)).on_hover_text(hint).clicked() {
                            chosen = Some(action);
                            ui.close();
                        }
                    }
                });
                if let Some(action) = chosen {
                    self.power_ask = Some(PowerAsk {
                        machine_id: m.id.clone(),
                        name: m.name.clone(),
                        action,
                        user: mv.stats.as_ref().and_then(|s| s.user.clone()),
                    });
                }
                if busy {
                    spinner(ui);
                }
            }
        });
        if !mv.online {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if mv.can_wake {
                    let text = if mv.waking { "Wake up again" } else { "Wake up" };
                    let b = ui
                        .add_enabled(self.job_wake.is_none(), egui::Button::new(RichText::new(text).size(15.0)).min_size(Vec2::new(120.0, 34.0)))
                        .on_hover_text(WAKE_HINT);
                    if b.clicked() {
                        self.start_wake(ctx, &m.id, &m.name);
                    }
                    if mv.waking || self.job_wake.is_some() {
                        spinner(ui);
                        ui.label(RichText::new("Waking up: the wake signal was sent, waiting for it to come online...").color(ACCENT));
                    } else if mv.asleep {
                        ui.label(RichText::new("Asleep: it said it was going to sleep.").color(MUTED));
                    } else {
                        ui.label(RichText::new("Asleep, switched off or not connected to the internet.").color(MUTED));
                    }
                } else {
                    let text = if mv.asleep {
                        "This computer went to sleep."
                    } else {
                        "This computer is switched off or not connected to the internet."
                    };
                    ui.label(RichText::new(text).color(MUTED))
                    .on_hover_text("To wake it from here, its Farlink host must be updated and online once (Farlink then knows its network card)");
                }
            });
        }

        if self.grant.open {
            ui.add_space(10.0);
            self.grant_card(ctx, ui, m);
        }

        ui.add_space(14.0);
        // Double-clicking the screens picture does what "Control" does.
        if self.screens_card(ui, m, mv.online) {
            self.connect_machine(ctx, m, false);
        }

        if let Some(r) = &mv.ups {
            ui.add_space(14.0);
            let note = self
                .ups_note
                .as_ref()
                .filter(|n| n.machine_id == m.id && n.at.elapsed() < Duration::from_secs(120))
                .map(|n| (n.text.clone(), n.ok));
            let test = UpsTestButton {
                busy: self
                    .job_ups_test
                    .as_ref()
                    .is_some_and(|(id, _)| *id == m.id),
                note,
            };
            if ups_card(ui, r, mv.online, now_secs(), &test) {
                self.ups_ask = Some((m.id.clone(), m.name.clone()));
            }
            if self.demo && std::env::var_os("FARLINK_SHOT_UPS").is_some() {
                ui.scroll_to_cursor(Some(egui::Align::Center)); // screenshot of this card
            }
        }
        if let Some(s) = mv.stats.as_ref().filter(|_| mv.online) {
            ui.add_space(14.0);
            stats_card(ui, s, &mv.load);
        }
        if let Some(r) = &mv.disk_health {
            ui.add_space(14.0);
            disk_health_card(ui, r, now_secs());
            if self.demo && std::env::var_os("FARLINK_SHOT_DISKS").is_some() {
                ui.scroll_to_cursor(Some(egui::Align::Center)); // screenshot of this card
            }
        }

        if self.overview.as_ref().is_none_or(|o| o.role == "admin") {
            ui.add_space(14.0);
            self.history_card(ctx, ui, &m.id);
        }

        // Removing the host is always the last block: kept away from the
        // buttons used every day. Windows only for now (`crate::uninstall`).
        if self.overview.as_ref().is_none_or(|o| o.role == "admin")
            && m.os.to_lowercase().contains("windows")
        {
            ui.add_space(14.0);
            card(ui, f32::INFINITY, |ui| {
                ui.horizontal(|ui| {
                    let b = egui::Button::new(RichText::new("Uninstall host...").size(15.0).color(DANGER))
                        .min_size(Vec2::new(150.0, 34.0));
                    if ui
                        .add_enabled(mv.online && self.job_uninstall.is_none(), b)
                        .on_hover_text("Remove Farlink from this computer for good: you won't reach it again (asks first)")
                        .clicked()
                    {
                        self.uninstall_ask = Some(UninstallAsk {
                            machine_id: m.id.clone(),
                            name: m.name.clone(),
                            typed: String::new(),
                            user: mv.stats.as_ref().and_then(|s| s.user.clone()),
                            focus: true,
                        });
                    }
                    if self.job_uninstall.is_some() {
                        spinner(ui);
                    } else {
                        ui.label(
                            RichText::new("Removes Farlink from this computer for good")
                                .color(MUTED),
                        );
                    }
                });
            });
        }
        if self.demo && std::env::var_os("FARLINK_SHOT_HISTORY").is_some() {
            ui.scroll_to_cursor(Some(egui::Align::BOTTOM)); // screenshot of the history card
        }
    }

    /// "When it is used": the average day of the selected computer and, open
    /// on a click, every day (fetched now and then; sample data in the demo).
    fn history_card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, machine_id: &str) {
        use crate::activity_history as hist;
        match take_job(&mut self.job_history) {
            Some(Ok((id, view))) => {
                if let Some(h) = self.history.as_mut().filter(|h| h.machine == id) {
                    h.view = Some(view);
                    h.error = None;
                }
            }
            Some(Err(e)) => {
                if let Some(h) = self.history.as_mut() {
                    h.error = Some(e);
                }
            }
            None => {}
        }
        let stale = self
            .history
            .as_ref()
            .is_none_or(|h| h.machine != machine_id || h.at.elapsed() > HISTORY_REFRESH);
        if stale && self.job_history.is_none() {
            let same = self
                .history
                .as_ref()
                .is_some_and(|h| h.machine == machine_id);
            if !same {
                self.history = Some(HistoryState {
                    machine: machine_id.to_string(),
                    view: None,
                    error: None,
                    at: Instant::now(),
                });
            }
            let h = self.history.as_mut().unwrap();
            h.at = Instant::now();
            if self.demo {
                let now = now_secs();
                let offset = if machine_id == "demo-office" { 60 } else { 0 };
                let days = if machine_id == "demo-office" {
                    hist::KEEP_DAYS
                } else {
                    9
                };
                h.view = Some(hist::summarize(&hist::sample_slots(now, days, offset), now));
            } else if let Some(api) = self.api() {
                let id = machine_id.to_string();
                self.job_history = Some(spawn_job(ctx, move || {
                    api.activity_history(&id).map(|v| (id, v))
                }));
            }
        }
        let h = self.history.as_ref().filter(|h| h.machine == machine_id);
        let view = h.and_then(|h| h.view.as_ref());
        let error = h.and_then(|h| h.error.as_deref());
        history_card_ui(
            ui,
            view,
            error,
            &mut self.history_open,
            &mut self.history_all,
        );
    }

    fn grant_card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, m: &MachineSummary) {
        card(ui, f32::INFINITY, |ui| {
            ui.label(RichText::new("Temporary access").size(16.0).strong());
            ui.label(RichText::new("Someone opens the link in a browser or in this app. You can withdraw it at any time.").color(MUTED));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("For");
                ui.add(
                    egui::TextEdit::singleline(&mut self.grant.label)
                        .hint_text("e.g. Support for Ana")
                        .desired_width(200.0),
                );
                ui.label("Allowed to");
                ui.radio_value(&mut self.grant.view_only, true, "only watch");
                ui.radio_value(&mut self.grant.view_only, false, "watch and control");
            });
            ui.horizontal(|ui| {
                ui.label("Works for");
                for (mins, label) in [
                    (30, "30 min"),
                    (120, "2 hours"),
                    (480, "8 hours"),
                    (1440, "1 day"),
                    (10080, "1 week"),
                ] {
                    let sel = self.grant.minutes == mins;
                    if ui.add(egui::Button::new(label).selected(sel)).clicked() {
                        self.grant.minutes = mins;
                    }
                }
                ui.add_space(10.0);
                let busy = self.job_grant.is_some();
                if primary_button(ui, if busy { "Creating..." } else { "Create link" }).clicked()
                    && !busy
                {
                    if self.demo {
                        self.grant.result = Some(format!(
                            "https://remote.example.com/g/{}",
                            crate::util::random_token(10)
                        ));
                    } else if let Some(api) = self.api() {
                        let (id, mins, vo, label) = (
                            m.id.clone(),
                            self.grant.minutes,
                            self.grant.view_only,
                            self.grant.label.clone(),
                        );
                        self.job_grant = Some(spawn_job(ctx, move || {
                            api.create_grant(&id, mins, vo, &label)
                        }));
                    }
                }
            });
            if let Some(url) = self.grant.result.clone() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&url).monospace().color(ACCENT));
                    if ui.button("Copy").clicked() {
                        ctx.copy_text(url.clone());
                        self.toast("Link copied");
                    }
                });
            }
            let active: Vec<_> = self
                .overview
                .as_ref()
                .map(|o| {
                    o.grants
                        .iter()
                        .filter(|g| g.grant.machine_id == m.id && g.status == "active")
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if !active.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("ACTIVE LINKS").size(11.0).color(MUTED));
                let now = self.overview.as_ref().map_or(now_secs(), |o| o.now);
                for g in active {
                    ui.horizontal(|ui| {
                        badge(ui, g.grant.view_only);
                        ui.label(if g.grant.label.is_empty() {
                            "-"
                        } else {
                            &g.grant.label
                        });
                        ui.label(
                            RichText::new(format!(
                                "ends in {}",
                                human_duration(g.grant.expires.saturating_sub(now))
                            ))
                            .color(MUTED),
                        );
                        if ui.button("Copy").clicked() {
                            ctx.copy_text(g.url.clone());
                        }
                        if ui
                            .add(egui::Button::new(RichText::new("Withdraw").color(DANGER)))
                            .clicked()
                            && let Some(api) = self.api()
                        {
                            let t = g.grant.token.clone();
                            self.job_revoke = Some(spawn_job(ctx, move || api.revoke(&t)));
                        }
                    });
                }
            }
        });
    }

    /// The administrator's notes about a computer in their own window (from
    /// the list's right-click menu), saved on the relay: the web admin shows
    /// and edits the same text. While nothing is typed the text follows the relay.
    fn notes_window(&mut self, ctx: &egui::Context) {
        let Some(e) = self.notes_edit.as_mut() else {
            return;
        };
        let current = self
            .overview
            .as_ref()
            .and_then(|o| o.machines.iter().find(|m| m.machine.id == e.machine_id));
        let Some(current) = current else {
            self.notes_edit = None; // the computer was removed
            return;
        };
        e.name = current.machine.name.clone();
        if e.text == e.saved && current.machine.notes != e.saved {
            e.text = current.machine.notes.clone();
            e.saved = current.machine.notes.clone();
        }
        let saving = self.job_notes.is_some();
        let (mut save, mut close) = (false, false);
        let vid = ViewportId::from_hash_of(("farlink-notes", &e.machine_id));
        let builder = ViewportBuilder::default()
            .with_title(format!("{} - Notes", e.name))
            .with_inner_size([520.0, 360.0])
            .with_min_inner_size([360.0, 240.0]);
        ctx.show_viewport_immediate(vid, builder, |ui, _| {
            if ui.ctx().input(|i| i.viewport().close_requested()) {
                close = true;
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(16)))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("Notes about {}", e.name))
                            .size(17.0)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "Only administrators see them. The web admin shows the same notes.",
                        )
                        .color(MUTED),
                    );
                    ui.add_space(8.0);
                    let dirty = e.text != e.saved;
                    egui::Panel::bottom("notes-buttons")
                        .frame(egui::Frame::new().inner_margin(Margin::symmetric(0, 8)))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let b = egui::Button::new(
                                    RichText::new("Save")
                                        .strong()
                                        .color(Color32::from_rgb(6, 32, 25)),
                                )
                                .fill(ACCENT);
                                if ui.add_enabled(dirty && !saving, b).clicked() {
                                    save = true;
                                }
                                if ui.button(if dirty { "Cancel" } else { "Close" }).clicked() {
                                    close = true;
                                }
                            });
                        });
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_sized(
                                ui.available_size(),
                                egui::TextEdit::multiline(&mut e.text)
                                    .hint_text("Where it is, who uses it, anything to remember...")
                                    .char_limit(crate::grants::MAX_NOTES),
                            );
                        });
                });
        });
        if save {
            let id = e.machine_id.clone();
            let text = e.text.trim_end().to_string();
            self.notes_edit = None;
            if let Some(mv) = self
                .overview
                .as_mut()
                .and_then(|o| o.machines.iter_mut().find(|x| x.machine.id == id))
            {
                mv.machine.notes = text.clone();
            }
            if !self.demo
                && let Some(api) = self.api()
            {
                self.job_notes = Some(spawn_job(ctx, move || api.set_notes(&id, &text)));
            }
        } else if close {
            self.notes_edit = None;
        }
    }

    /// Returns true when the picture was double-clicked to connect (online, no open connection).
    fn screens_card(&mut self, ui: &mut egui::Ui, m: &MachineSummary, online: bool) -> bool {
        let mut connect = false;
        let session_idx = self
            .sessions
            .iter()
            .position(|s| s.machine_id.as_deref() == Some(m.id.as_str()) && s.shell.is_none());
        let monitors = session_idx
            .map(|i| {
                self.sessions[i]
                    .handle
                    .shared
                    .lock()
                    .unwrap()
                    .monitors
                    .clone()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| m.monitors.clone());
        card(ui, f32::INFINITY, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Screens").size(16.0).strong());
                if let Some(e) = self
                    .preview
                    .as_ref()
                    .filter(|p| p.machine_id == m.id)
                    .and_then(|p| p.error.as_ref())
                {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Preview: {e}"))
                                .color(AMBER)
                                .size(12.5),
                        );
                    });
                }
            });
            ui.add_space(6.0);
            if monitors.is_empty() {
                ui.label(
                    RichText::new("The screen layout appears after the first connection.")
                        .color(MUTED),
                );
                return;
            }
            // Arrangement diagram with live pictures when connected.
            let (vx, vy, vw, vh) = crate::desktop::virtual_bounds(&monitors);
            let avail_w = ui.available_width().min(760.0);
            let scale = (avail_w / vw as f32).min(260.0 / vh as f32);
            let can_connect = online && session_idx.is_none();
            let preview_failed = self
                .preview
                .as_ref()
                .is_some_and(|p| p.machine_id == m.id && p.error.is_some());
            // A Files-only connection never brings pictures.
            let loading = online
                && match session_idx {
                    Some(i) => !self.sessions[i].files_only,
                    None => !preview_failed,
                };
            let (area, _) =
                ui.allocate_exact_size(Vec2::new(avail_w, vh as f32 * scale + 8.0), Sense::hover());
            let key = m.id.clone();
            let mut forget: Option<String> = None;
            // "Take screenshot": the picture of an open connection, or the
            // monitor to ask the computer for at full size.
            let mut shoot: Option<(Result<Arc<Frame>, MonitorInfo>, String)> = None;
            let painter = ui.painter_at(area);
            let off = Vec2::new((avail_w - vw as f32 * scale) / 2.0, 4.0);
            for mon in &monitors {
                let r = Rect::from_min_size(
                    area.min
                        + off
                        + Vec2::new((mon.x - vx) as f32 * scale, (mon.y - vy) as f32 * scale),
                    Vec2::new(mon.width as f32 * scale, mon.height as f32 * scale),
                )
                .shrink(3.0);
                painter.rect_filled(r, CornerRadius::same(4), PANEL2);
                let tex = session_idx
                    .and_then(|i| self.sessions[i].textures.get(&mon.index).map(|t| t.0.id()))
                    .or_else(|| {
                        let p = self.preview.as_ref().filter(|p| p.machine_id == m.id)?;
                        p.textures.get(&mon.index).map(|t| t.id())
                    });
                let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                if let Some(tex) = tex {
                    painter.image(tex, r.shrink(2.0), uv, Color32::WHITE);
                } else {
                    let inner = r.shrink(2.0);
                    painter.rect_filled(
                        inner,
                        CornerRadius::same(3),
                        Color32::from_rgb(20, 30, 42),
                    );
                    // The picture from last time, faded, until a new one comes.
                    if let Some(old) = self
                        .preview_memory
                        .get(&m.id)
                        .and_then(|t| t.get(&mon.index))
                    {
                        painter.image(old.id(), inner, uv, Color32::from_gray(85));
                    }
                    if loading {
                        loading_animation(
                            &painter.with_clip_rect(inner),
                            inner,
                            ui.input(|i| i.time) as f32,
                        );
                        animate(ui.ctx(), ANIMATION_FRAME);
                    }
                }
                let border = Stroke::new(1.5, if mon.primary { ACCENT } else { LINE });
                painter.rect_stroke(r, CornerRadius::same(4), border, StrokeKind::Inside);
                // Users get no sizes: just which screen it is.
                let simple = self.overview.as_ref().is_some_and(|o| o.role != "admin");
                let name = if simple {
                    format!("Screen {}", mon.index + 1)
                } else {
                    mon.label()
                };
                let label = format!("{name}{}", if mon.primary { " · main" } else { "" });
                let galley = painter.layout_no_wrap(label, FontId::proportional(12.5), TEXT);
                let lp = r.left_bottom() + Vec2::new(8.0, -8.0 - galley.size().y);
                painter.rect_filled(
                    Rect::from_min_size(
                        lp - Vec2::new(5.0, 2.0),
                        galley.size() + Vec2::new(10.0, 4.0),
                    ),
                    CornerRadius::same(4),
                    Color32::from_black_alpha(180),
                );
                painter.galley(lp, galley, TEXT);
                // Double-click: connect with control. Right-click: where its window opens.
                let resp = ui.interact(
                    r,
                    ui.scope_id().with(("screen-preview", mon.index)),
                    Sense::click(),
                );
                if can_connect && resp.double_clicked() {
                    connect = true;
                }
                let resp = if can_connect {
                    resp.on_hover_text("Double-click to control this computer")
                } else {
                    resp
                };
                let fp = monitor_fingerprint(mon);
                let place = self.layouts.get(&key, &fp);
                // Full size from an open connection, else asked from the computer.
                let picture = || -> Option<Result<Arc<Frame>, MonitorInfo>> {
                    if let Some(i) = session_idx {
                        let shared = self.sessions[i].handle.shared.lock().unwrap();
                        return shared
                            .canvases
                            .get(&mon.index)
                            .and_then(|c| c.frame.clone())
                            .map(|f| Ok(Arc::new(f)));
                    }
                    Some(Err(mon.clone()))
                };
                let can_shoot = tex.is_some()
                    && (session_idx.is_some() || online)
                    && self.job_save_shot.is_none();
                // People get no screenshot or window-place menu.
                if !simple {
                    resp.context_menu(|ui| {
                        if ui
                            .add_enabled(can_shoot, egui::Button::new("Take screenshot"))
                            .clicked()
                        {
                            if let Some(f) = picture() {
                                shoot = Some((f, mon.label()));
                            }
                            ui.close();
                        }
                        ui.separator();
                        let text = match place {
                            Some(p) => format!(
                                "Window remembered at {:.0}, {:.0} · {:.0}×{:.0}{}",
                                p.x,
                                p.y,
                                p.w,
                                p.h,
                                if p.fullscreen { " · full screen" } else { "" }
                            ),
                            None => "Window not placed yet: opens side by side".to_string(),
                        };
                        ui.label(RichText::new(text).color(MUTED).size(12.0));
                        if ui
                            .add_enabled(
                                place.is_some(),
                                egui::Button::new("Forget window position"),
                            )
                            .clicked()
                        {
                            forget = Some(fp.clone());
                            ui.close();
                        }
                    });
                }
            }
            if let Some((picture, screen)) = shoot {
                let name = m.name.clone();
                let (api, demo, id) = (self.api(), self.demo, m.id.clone());
                if picture.is_err() {
                    self.toast("Taking a screenshot…");
                }
                self.job_save_shot = Some(spawn_job(ui.ctx(), move || {
                    let frame = match picture {
                        Ok(f) => f,
                        Err(mon) if demo => Arc::new(crate::desktop::TestPattern::render(
                            &mon,
                            (now_secs() / 5) as u32,
                            None,
                        )),
                        Err(mon) => {
                            let api = api.ok_or_else(|| anyhow::anyhow!("not signed in"))?;
                            Arc::new(api.screenshot(&id, mon.index)?)
                        }
                    };
                    save_screenshot(&frame, &name, &screen)
                }));
            }
            if let Some(fp) = forget {
                self.layouts.forget_monitor(&key, &fp);
                self.layouts_dirty = Some(Instant::now());
            }
        });
        connect
    }

    // -------------------------------------------------------------- monitor windows

    fn monitor_windows(&mut self, ctx: &egui::Context) {
        let local = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(Vec2::new(1920.0, 1080.0));
        let mut dirty = false;
        let mut to_close = Vec::new();
        let mut new_scale = None;
        let mut new_quality = None;
        let mut new_hidden = None;
        let mut files_moved = false;
        let mut mute_changed = false;
        let mut no_screen: Vec<String> = Vec::new();
        let mut recorded: Vec<String> = Vec::new();
        // Administrators record screens (never through a temporary link).
        let admin = self.overview.as_ref().is_none_or(|o| o.role == "admin");
        for s in &mut self.sessions {
            s.can_record = admin && s.machine_id.is_some();
            // The window holding the keyboard didn't draw its picture last
            // frame (closed, view only, gone): give the keyboard back.
            if !std::mem::take(&mut s.hold_seen) {
                s.release_hold();
            }
            if std::mem::take(&mut s.controls_changed)
                && let Some(key) = s.key.clone()
            {
                new_hidden = Some((key, s.controls_hidden));
            }
            if std::mem::take(&mut s.scale_changed) {
                new_scale = Some(s.scale);
            }
            if std::mem::take(&mut s.quality_changed) {
                new_quality = Some((s.quality, s.machine_id.clone()));
            }
            let (monitors, live) = {
                let mut sh = s.handle.shared.lock().unwrap();
                // Text copied on the remote computer goes on this one's clipboard.
                if let Some(text) = sh.clipboard_in.take() {
                    ctx.copy_text(text);
                }
                (sh.monitors.clone(), sh.state == ConnState::Live)
            };
            if !live {
                continue;
            }
            let Some(key) = s.key.clone() else { continue };
            // A screen connection to a helper with no screen (nobody signed
            // in to an X11 desktop): nothing to open; say why and close it.
            if monitors.is_empty() && !s.files_only && s.shell.is_none() {
                let why = s.handle.shared.lock().unwrap().notice.clone();
                no_screen.push(format!(
                    "{}: {}",
                    s.name,
                    why.unwrap_or_else(|| "no screen to show".into())
                ));
                to_close.push(s.id);
                continue;
            }
            s.load_controls(&self.cfg);
            if std::mem::take(&mut s.mute_toggled) {
                self.cfg.toggle_muted(&key);
                mute_changed = true;
            }
            // Screen connections play the computer's sound unless it is muted.
            s.handle
                .set_sound(!s.files_only && s.shell.is_none() && !self.cfg.muted.contains(&key));
            for mon in &monitors {
                if s.files_only {
                    continue;
                }
                let fp = monitor_fingerprint(mon);
                let builder = s
                    .builders
                    .entry(mon.index)
                    .or_insert_with(|| {
                        let mut place = self.layouts.get(&key, &fp).unwrap_or_else(|| {
                            default_place(
                                mon.index as usize,
                                monitors.len(),
                                mon.width,
                                mon.height,
                                (local.x, local.y),
                            )
                        });
                        if s.scale == ScaleMode::Original {
                            let size = original_window_size(
                                mon,
                                ctx.pixels_per_point(),
                                Some(local),
                                !s.controls_hidden,
                            );
                            (place.w, place.h) = (size.x, size.y);
                        }
                        // Full screen and maximised at once can't be left on GNOME:
                        // open in full screen only and maximise when leaving it.
                        if place.fullscreen && place.maximized {
                            place.maximized = false;
                            s.max_before_fullscreen.insert(mon.index);
                        }
                        ViewportBuilder::default()
                            .with_title(format!(
                                "{} - Screen {} ({}x{})",
                                s.name,
                                mon.index + 1,
                                mon.width,
                                mon.height
                            ))
                            .with_position([place.x, place.y])
                            .with_inner_size([place.w, place.h])
                            .with_min_inner_size([320.0, 200.0])
                            .with_fullscreen(place.fullscreen)
                            .with_maximized(place.maximized)
                    })
                    .clone();
                let vid = ViewportId::from_hash_of(("farlink-monitor", s.id, mon.index));
                if s.raise {
                    // Every screen window back from minimised and to the front;
                    // the first one last, so it ends up with the focus.
                    ctx.send_viewport_cmd_to(vid, ViewportCommand::Minimized(false));
                    if mon.index != monitors[0].index {
                        ctx.send_viewport_cmd_to(vid, ViewportCommand::Focus);
                    }
                }
                let layouts = &mut self.layouts;
                let result = ctx.show_viewport_immediate(vid, builder, |ui, _class| {
                    monitor_window(ui, s, mon, &key, &fp, layouts)
                });
                match result {
                    MonitorResult::Moved => dirty = true,
                    MonitorResult::Disconnect => to_close.push(s.id),
                    MonitorResult::Nothing => {}
                }
            }
            if std::mem::take(&mut s.record_toggle) && !s.files_only {
                recorded.extend(s.toggle_recording(&monitors));
            }
            // A screen gone from the computer: its recording ends.
            let gone: Vec<u8> = s
                .recordings
                .keys()
                .filter(|i| s.files_only || !monitors.iter().any(|m| m.index == **i))
                .copied()
                .collect();
            for i in gone {
                if let Some(r) = s.recordings.remove(&i) {
                    recorded.push(recording_saved(r.rec.stop()));
                }
            }
            let (wait, failed) = s.record_step(&monitors);
            recorded.extend(failed);
            if let Some(wait) = wait {
                ctx.request_repaint_after(wait);
            }
            if std::mem::take(&mut s.raise)
                && let Some(first) = monitors.first().filter(|_| !s.files_only)
            {
                ctx.send_viewport_cmd_to(
                    ViewportId::from_hash_of(("farlink-monitor", s.id, first.index)),
                    ViewportCommand::Focus,
                );
            }
            // Tell the helper which screens are actually visible here; it stops
            // capturing closed or minimised ones.
            let visible: Vec<u8> = monitors
                .iter()
                .map(|m| m.index)
                .filter(|i| {
                    !s.files_only && (!s.minimized.contains(i) || s.recordings.contains_key(i))
                })
                .collect();
            if s.last_watch.as_ref() != Some(&visible) {
                s.handle.send(SessionMsg::Watch {
                    monitors: visible.clone(),
                });
                s.last_watch = Some(visible);
            }
            if s.files.is_some() {
                let vid = ViewportId::from_hash_of(("farlink-files", s.id));
                let builder = ViewportBuilder::default()
                    .with_title(format!("{} - Files", s.name))
                    .with_inner_size([1274.0, 620.0])
                    .with_min_inner_size([640.0, 360.0]);
                let closed = ctx.show_viewport_immediate(vid, builder, |ui, _| files_window(ui, s));
                // Remember where the browser is, here and on that computer.
                let (local_changed, remote_changed) = s.note_files();
                if local_changed {
                    self.cfg.files_local.clone_from(&s.files_local);
                    files_moved = true;
                }
                if remote_changed && let Some(key) = &s.key {
                    self.cfg
                        .files_remote
                        .insert(key.clone(), s.files_remote.clone());
                    files_moved = true;
                }
                if closed {
                    s.files = None;
                }
            } else {
                // Another connection's browser may have moved on since.
                s.files_local.clone_from(&self.cfg.files_local);
            }
            if s.shell.is_some() {
                let vid = ViewportId::from_hash_of(("farlink-shell", s.id));
                let title = format!(
                    "{} - {}",
                    s.name,
                    s.shell.as_ref().map(ShellView::title).unwrap_or_default()
                );
                let builder = ViewportBuilder::default()
                    .with_title(title)
                    .with_inner_size([960.0, 600.0])
                    .with_min_inner_size([480.0, 260.0]);
                if ctx.show_viewport_immediate(vid, builder, |ui, _| shell_window(ui, s)) {
                    s.shell = None;
                }
            }
            if s.files_only && s.files.is_none() && s.shell.is_none() {
                to_close.push(s.id);
            }
        }
        if !to_close.is_empty() {
            self.sessions.retain_mut(|s| {
                if to_close.contains(&s.id) {
                    recorded.extend(s.stop_recordings());
                    return false;
                }
                true
            });
        }
        if let Some(text) = no_screen.pop() {
            self.toast(text);
        }
        if !recorded.is_empty() {
            self.toast(recorded.join("\n"));
        }
        if files_moved || mute_changed {
            self.save_cfg();
        }
        if let Some((q, machine)) = new_quality {
            // The compression is this computer's own; the rest is shared.
            let mut changed = false;
            if let Some(id) = machine
                && self.cfg.codec_remote.get(&id) != Some(&q.codec)
            {
                self.cfg.codec_remote.insert(id, q.codec);
                changed = true;
            }
            if q != self.cfg.quality {
                self.cfg.quality = q;
                changed = true;
            }
            if changed {
                self.save_cfg();
            }
        }
        if let Some((key, h)) = new_hidden
            && apply_hidden_controls(&mut self.sessions, &mut self.cfg, &key, h)
        {
            self.save_cfg();
        }
        if let Some(m) = new_scale
            && m != self.cfg.scale_mode
        {
            self.cfg.scale_mode = m;
            self.save_cfg();
        }
        if dirty && self.layouts_dirty.is_none() {
            self.layouts_dirty = Some(Instant::now());
        }
        if let Some(t) = self.layouts_dirty
            && t.elapsed() > Duration::from_millis(600)
        {
            if let Some(p) = &self.layouts_path
                && let Err(e) = self.layouts.save(p)
            {
                log::warn!("saving window positions: {e}");
            }
            self.layouts_dirty = None;
        }
        if self.layouts_dirty.is_some() {
            ctx.request_repaint_after(Duration::from_millis(700));
        }
    }

    fn screenshot_step(&mut self, ctx: &egui::Context) {
        let Some(path) = self.opts.screenshot.clone() else {
            return;
        };
        self.frames += 1;
        ctx.request_repaint();
        if self.frames >= 120 && !self.shot_requested {
            self.shot_requested = true;
            let done = self.shot_done.clone();
            let c = ctx.clone();
            ctx.send_viewport_cmd_to(
                ViewportId::ROOT,
                ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    let [w, h] = img.size;
                    let bytes: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = image::save_buffer(
                        &path,
                        &bytes,
                        w as u32,
                        h as u32,
                        image::ExtendedColorType::Rgba8,
                    ) {
                        eprintln!("screenshot failed: {e}");
                    }
                    done.store(true, Ordering::SeqCst);
                    c.request_repaint();
                })),
            );
        }
        if self.shot_done.load(Ordering::SeqCst) || self.frames > 600 {
            self.sessions.clear();
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
        }
    }
}

/// Keeps this app up to date from the server: checks at start-up, every
/// [`UPDATE_EVERY`] and when asked, and installs a newer version (it is used
/// after a restart).
#[derive(Default)]
struct Updater {
    shared: Arc<(Mutex<UpdaterState>, std::sync::Condvar)>,
}

const UPDATE_EVERY: Duration = Duration::from_secs(3600);

#[derive(Default, Clone)]
struct UpdaterState {
    server: String,
    started: bool,
    /// Wake the thread for a check now.
    wanted: bool,
    checking: bool,
    /// Short result of the last check ("up to date", an error...).
    text: String,
    error: bool,
    last_check: Option<Instant>,
    /// Version installed next to the running one, waiting for a restart
    /// (by itself once Farlink is not in use: `restart_when_idle`).
    installed: Option<String>,
}

impl Updater {
    fn start(&self, ctx: &egui::Context, server: &str, auto: bool) {
        {
            let mut st = self.shared.0.lock().unwrap();
            st.server = server.to_string();
            st.started = true;
            st.wanted = auto; // first check right away (unless switched off)
        }
        let shared = self.shared.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let (lock, cv) = &*shared;
            loop {
                let server = {
                    let mut st = lock.lock().unwrap();
                    loop {
                        let due = auto && st.last_check.is_none_or(|t| t.elapsed() >= UPDATE_EVERY);
                        if st.wanted || due {
                            break;
                        }
                        let wait = st
                            .last_check
                            .map_or(UPDATE_EVERY, |t| UPDATE_EVERY.saturating_sub(t.elapsed()));
                        st = cv
                            .wait_timeout(st, wait.max(Duration::from_secs(1)))
                            .unwrap()
                            .0;
                    }
                    st.wanted = false;
                    st.checking = true;
                    st.server.clone()
                };
                ctx.request_repaint();
                let (text, error, installed) = if server.is_empty() {
                    ("sign in to check for updates".to_string(), false, None)
                } else {
                    let already = lock.lock().unwrap().installed.clone();
                    match check_and_install(&server, already.as_deref()) {
                        // Nothing to say when up to date (the link's hover tells when it last looked).
                        Ok(v) => (String::new(), false, v),
                        Err(e) => {
                            log::warn!("update check: {e:#}");
                            ("could not check for updates".to_string(), true, None)
                        }
                    }
                };
                {
                    let mut st = lock.lock().unwrap();
                    st.checking = false;
                    st.text = text;
                    st.error = error;
                    st.last_check = Some(Instant::now());
                    if installed.is_some() {
                        st.installed = installed;
                    }
                }
                ctx.request_repaint();
            }
        });
    }

    fn started(&self) -> bool {
        self.shared.0.lock().unwrap().started
    }

    fn status(&self) -> UpdaterState {
        self.shared.0.lock().unwrap().clone()
    }

    fn set_server(&self, server: &str) {
        self.shared.0.lock().unwrap().server = server.to_string();
    }

    fn check_now(&self) {
        let mut st = self.shared.0.lock().unwrap();
        st.wanted = true;
        st.checking = true; // shown at once, before the thread wakes
        self.shared.1.notify_all();
    }

    /// The version waiting for a restart, if any.
    fn pending(&self) -> Option<String> {
        self.shared.0.lock().unwrap().installed.clone()
    }
}

/// Install the server's version if it is newer than the running one and not
/// installed already; returns that version. The program file is replaced
/// when this user may; otherwise (from the .deb, or in Program Files) the
/// new version goes to the per-user copy, which the installed program
/// starts from then on: no password asked, ever.
fn check_and_install(server: &str, already: Option<&str>) -> anyhow::Result<Option<String>> {
    let target = crate::util::current_target();
    let installed = already.unwrap_or(crate::VERSION);
    let Some(info) = crate::update::check(server, "farlink", target, installed)? else {
        return Ok(None);
    };
    let bytes = crate::update::download(server, &info)?; // checks size and SHA-256
    let exe = app_exe()?;
    if crate::update::can_replace(&exe) {
        crate::update::replace_exe_tested(&exe, &bytes, &info.version)?;
    } else {
        let copy = crate::update::user_copy()
            .ok_or_else(|| anyhow::anyhow!("no folder for the update"))?;
        crate::update::install_copy(&copy, &bytes, &info.version)?;
        log::info!("farlink {} put in {}", info.version, copy.display());
    }
    log::info!("updated farlink {} -> {}", crate::VERSION, info.version);
    Ok(Some(info.version))
}

/// How long nobody touches the open main window before an installed update
/// is started (a window hidden in the tray restarts at once).
const IDLE_BEFORE_RESTART: Duration = Duration::from_secs(10 * 60);

/// Whether to restart into an installed update now: nothing open (no
/// connections, no half-done dialog) and the window hidden in the tray or
/// untouched for [`IDLE_BEFORE_RESTART`].
fn restart_for_update(pending: bool, busy: bool, hidden: bool, idle: Duration) -> bool {
    pending && !busy && (hidden || idle >= IDLE_BEFORE_RESTART)
}

/// Start the (updated) program again and close this one; `hidden` = the
/// new one starts in the tray too.
fn restart_app(ctx: &egui::Context, hidden: bool) {
    let args = std::env::args_os()
        .skip(1)
        .filter(|a| a != crate::autostart::TRAY_SWITCH && !a.to_string_lossy().contains("/g/"))
        .chain(hidden.then(|| crate::autostart::TRAY_SWITCH.into()));
    match app_exe().and_then(|exe| restart_command(exe, args).spawn()) {
        Ok(_) => quit_app(ctx),
        Err(e) => log::warn!("restart: {e}"),
    }
}

/// The command that starts the app again. `LAUNCHER_ENV` is not passed on:
/// it tells the per-user copy that it is the copy, and the program restarted
/// is the installed one (`app_exe`), which must look for a newer copy again.
/// Kept, an older installed program (from the .deb) took itself for the
/// copy and ran its own old version again after every update.
fn restart_command(
    exe: PathBuf,
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .env_remove(crate::update::LAUNCHER_ENV)
        .env(RESTART_ENV, "1");
    cmd
}

/// Start-up size of the main window on a `monitor`-sized screen (points),
/// with `frame` = title bar and borders: the whole height, and at least 44 %
/// of the width (never less than the built-in 1298 points, never wider than
/// the screen).
fn main_window_size(monitor: Vec2, frame: Vec2) -> Vec2 {
    let w = (monitor.x * 0.44).max(MAIN_WIDTH).min(monitor.x - frame.x);
    Vec2::new(w, monitor.y - frame.y).max(MAIN_MIN)
}

/// Built-in size of the main window before the monitor is known.
const MAIN_WIDTH: f32 = 1298.0;
const MAIN_MIN: Vec2 = Vec2::new(820.0, 520.0);

impl ViewerApp {
    /// Once, as soon as the monitor and the window frame are known: make the
    /// main window as tall as the screen and at least 44 % of its width,
    /// at the top, keeping its middle where the window manager put it.
    fn size_main_window(&mut self, ctx: &egui::Context) {
        if self.sized || self.opts.screenshot.is_some() {
            return;
        }
        let info = ctx.input(|i| i.viewport().clone());
        let (Some(monitor), Some(outer), Some(inner)) =
            (info.monitor_size, info.outer_rect, info.inner_rect)
        else {
            return;
        };
        // The window manager adds the title bar a moment after the window
        // appears: wait for it (at most a second, some windows have none).
        let since = *self.sized_at.get_or_insert_with(Instant::now);
        if outer.size() == inner.size() && since.elapsed() < Duration::from_secs(1) {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        }
        self.sized = true;
        if info.maximized.unwrap_or(false)
            || info.fullscreen.unwrap_or(false)
            || monitor.min_elem() <= 0.0
        {
            return;
        }
        let size = main_window_size(monitor, outer.size() - inner.size());
        let mut x = outer.center().x - (size.x + outer.width() - inner.width()) / 2.0;
        if outer.min.x >= 0.0 {
            x = x.max(0.0);
        }
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(x, 0.0)));
    }
}

/// Really close the app (not just hide it to the tray).
fn quit_app(ctx: &egui::Context) {
    QUITTING.store(true, Ordering::SeqCst);
    ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
}

/// The controls of `key`'s screen windows were hidden or shown: the same in
/// every open connection to that computer (others keep their own), and
/// remembered for it. Returns whether the settings changed.
fn apply_hidden_controls(
    sessions: &mut [OpenSession],
    cfg: &mut ViewerConfig,
    key: &str,
    hidden: bool,
) -> bool {
    for s in sessions
        .iter_mut()
        .filter(|s| s.key.as_deref() == Some(key))
    {
        s.controls_hidden = hidden;
    }
    cfg.set_controls_hidden(key, hidden)
}

#[derive(Debug)]
enum MonitorResult {
    Nothing,
    Moved,
    Disconnect,
}

/// Contents of one remote-monitor window.
fn monitor_window(
    ui: &mut egui::Ui,
    s: &mut OpenSession,
    mon: &MonitorInfo,
    key: &str,
    fp: &str,
    layouts: &mut LayoutStore,
) -> MonitorResult {
    let ctx = ui.ctx().clone();
    let mut result = MonitorResult::Nothing;
    let info = ctx.input(|i| i.viewport().clone());
    let ppp = ctx.pixels_per_point();
    let bar = !s.controls_hidden;
    let applied = s.applied_scale.insert(mon.index, (s.scale, bar));
    if applied.is_some_and(|a| a != (s.scale, bar))
        && s.scale == ScaleMode::Original
        && !info.fullscreen.unwrap_or(false)
        && !info.maximized.unwrap_or(false)
    {
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(original_window_size(
            mon,
            ppp,
            info.monitor_size,
            bar,
        )));
    }
    if let (Some(outer), Some(inner)) = (info.outer_rect, info.inner_rect) {
        let fullscreen = info.fullscreen.unwrap_or(false);
        let maximized = info.maximized.unwrap_or(false);
        let place = match layouts.get(key, fp) {
            // Keep the normal size/position while full screen or maximised
            // (and that it goes back to maximised after full screen).
            Some(old) if fullscreen || maximized => {
                let maximized = if fullscreen {
                    s.max_before_fullscreen.contains(&mon.index)
                } else {
                    maximized
                };
                WindowPlace {
                    fullscreen,
                    maximized,
                    ..old
                }
            }
            _ => WindowPlace {
                x: outer.min.x,
                y: outer.min.y,
                w: inner.width(),
                h: inner.height(),
                fullscreen,
                maximized,
            },
        };
        if layouts.set(key, fp, place) {
            result = MonitorResult::Moved;
        }
    }
    if info.minimized.unwrap_or(false) {
        s.minimized.insert(mon.index);
    } else {
        s.minimized.remove(&mon.index);
    }
    // Closing any screen window (×) ends the connection, like "Disconnect".
    if info.close_requested() {
        return MonitorResult::Disconnect;
    }
    let (view_only, locked, stats) = {
        let sh = s.handle.shared.lock().unwrap();
        (
            sh.view_only,
            sh.view_locked,
            LinkStats {
                fps: sh.fps,
                kbps: sh.kbps,
                latency: sh.latency,
                route: sh.route.clone(),
            },
        )
    };
    let picture_id = egui::Id::unique(("farlink-screen-picture", mon.index));
    if !view_only {
        keep_keys_for_remote(ui, picture_id);
    }
    let screen = ui.max_rect();
    let overlay = if s.controls_hidden {
        let r = s.reveal.entry(mon.index).or_default();
        let now = Instant::now();
        r.step(
            ctx.pointer_hover_pos().map(|p| p.y - screen.min.y),
            screen.height(),
            egui::Popup::is_any_open(&ctx),
            now,
        );
        if let Some(wait) = r.wait(now) {
            ctx.request_repaint_after(wait);
        }
        r.shown
            .then(|| Rect::from_min_size(screen.min, Vec2::new(screen.width(), BAR_HEIGHT)))
    } else {
        s.reveal.remove(&mon.index);
        None
    };
    if !s.controls_hidden {
        egui::Panel::top("bar")
            .exact_size(BAR_HEIGHT)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(10, 5)),
            )
            .show(ui, |ui| {
                monitor_bar(ui, s, mon, view_only, locked, &stats, &mut result)
            });
    } else if let Some(bar) = overlay {
        egui::Area::new(egui::Id::unique(("farlink-bar", mon.index)))
            .order(egui::Order::Foreground)
            .fixed_pos(bar.min)
            .show(&ctx, |ui| {
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        let size = Vec2::new(bar.width() - 20.0, BAR_HEIGHT - 10.0);
                        ui.allocate_ui_with_layout(
                            size,
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_min_size(size);
                                monitor_bar(ui, s, mon, view_only, locked, &stats, &mut result);
                            },
                        );
                    });
            });
    }
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(Color32::BLACK))
        .show(ui, |ui| {
            let avail = ui.available_rect_before_wrap();
            let Some((tex, _)) = s.textures.get(&mon.index) else {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("Waiting for the picture...").color(MUTED));
                });
                return;
            };
            let (tex, size) = (tex.id(), tex.size_vec2());
            let sense = if view_only {
                Sense::hover()
            } else {
                Sense::click_and_drag()
            };
            // One remote pixel = one physical pixel here.
            let original = Vec2::new(mon.width.max(1) as f32, mon.height.max(1) as f32) / ppp;
            match s.scale {
                ScaleMode::Fit => {
                    let rect = fit_rect(avail, size.x, size.y);
                    let resp = picture_area(ui, avail, picture_id, sense);
                    screen_picture(
                        ui,
                        s,
                        mon,
                        tex,
                        rect,
                        below(avail, overlay),
                        resp.hovered(),
                        view_only,
                    );
                }
                ScaleMode::Original
                    if original.x <= avail.width() + 0.5 && original.y <= avail.height() + 0.5 =>
                {
                    let rect = snap_rect(Rect::from_center_size(avail.center(), original), ppp);
                    let resp = picture_area(ui, avail, picture_id, sense);
                    screen_picture(
                        ui,
                        s,
                        mon,
                        tex,
                        rect,
                        below(avail, overlay),
                        resp.hovered(),
                        view_only,
                    );
                }
                ScaleMode::Original => {
                    // Bigger than the window: scroll bars (not the wheel — that goes to
                    // the remote computer), kept beside the picture rather than over it.
                    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                    egui::ScrollArea::both()
                        .scroll_source(egui::containers::scroll_area::ScrollSource::SCROLL_BAR)
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            let (outer, _) = ui.allocate_exact_size(
                                original.max(ui.available_size()),
                                Sense::hover(),
                            );
                            let resp = ui.interact(outer, picture_id, sense);
                            let rect =
                                snap_rect(Rect::from_center_size(outer.center(), original), ppp);
                            let visible = below(ui.clip_rect(), overlay);
                            screen_picture(
                                ui,
                                s,
                                mon,
                                tex,
                                rect,
                                visible,
                                resp.hovered(),
                                view_only,
                            );
                        });
                }
            }
        });
    result
}

/// The picture's place in a screen window, under a fixed id (it holds the
/// keyboard focus: [`keep_keys_for_remote`]).
fn picture_area(ui: &mut egui::Ui, rect: Rect, id: egui::Id, sense: Sense) -> egui::Response {
    ui.allocate_rect(rect, Sense::hover());
    ui.interact(rect, id, sense)
}

/// While controlling, the picture keeps egui's keyboard focus and keeps
/// Tab, the arrows and Esc: otherwise egui moves its focus to the bar's
/// buttons on Tab/arrows, and the next Space or Enter clicks one of them
/// (Disconnect...) instead of reaching the remote computer. A text field
/// being typed in, or an open menu, keeps the keyboard. Called before the
/// bar is drawn.
fn keep_keys_for_remote(ui: &egui::Ui, picture: egui::Id) {
    let ctx = ui.ctx();
    if ctx.text_edit_focused() || egui::Popup::is_any_open(ctx) {
        return;
    }
    let layer = ui.layer_id();
    let all = egui::EventFilter {
        tab: true,
        horizontal_arrows: true,
        vertical_arrows: true,
        escape: true,
    };
    ctx.memory_mut(|m| {
        // The lock filter below only counts from the picture's second frame
        // with the focus; until then egui still moves the focus on Tab. Let
        // that happen here, first, rather than at the bar's buttons: the
        // picture is the first widget, and a "give the focus to the next
        // one" left over goes to `sink`, which never keeps it.
        m.interested_in_focus(picture, layer);
        m.interested_in_focus(picture.with("sink"), layer);
        if !m.has_focus(picture) {
            m.request_focus(picture);
        }
        m.set_focus_lock_filter(picture, all);
    });
}

/// Speed of a session, for the screen window's bar.
struct LinkStats {
    fps: f32,
    kbps: f32,
    latency: crate::net::Latency,
    route: crate::net::Route,
}

impl LinkStats {
    /// "30 fps · 512 KB/s · 45 ms · via relay"
    fn line(&self) -> String {
        let ms = self
            .latency
            .total_ms()
            .map_or(String::new(), |t| format!(" · {t:.0} ms"));
        format!(
            "{:.0} fps · {:.0} KB/s{ms} · {}",
            self.fps,
            self.kbps,
            self.route.short()
        )
    }

    fn hover(&self) -> String {
        format!("{}\n\n{}", self.latency.describe(), self.route.describe())
    }
}

/// The controls of a screen window (top bar, or shown over the picture
/// while hidden).
fn monitor_bar(
    ui: &mut egui::Ui,
    s: &mut OpenSession,
    mon: &MonitorInfo,
    view_only: bool,
    locked: bool,
    stats: &LinkStats,
    result: &mut MonitorResult,
) {
    let ctx = ui.ctx().clone();
    ui.horizontal_centered(|ui| {
        if let Some(v) = view_only_toggle(ui, view_only, locked) {
            s.handle.set_view_only(v);
        }
        ui.label(RichText::new(format!("{} · {}", s.name, mon.label())).strong());
        ui.label(RichText::new(stats.line()).color(MUTED).size(12.0)).on_hover_text(stats.hover());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("Disconnect").clicked() {
                *result = MonitorResult::Disconnect;
            }
            if s.can_record {
                // All screens record together; this window shows its own file.
                let any = s.recordings.get(&mon.index).or_else(|| s.recordings.values().next());
                let resp = match any {
                    Some(r) => {
                        ctx.request_repaint_after(Duration::from_millis(500));
                        let hint = match s.recordings.get(&mon.index) {
                            Some(own) => format!(
                                "Recording every screen, each to its own file; this one to {}. Click to stop and save them all",
                                own.rec.path().display()
                            ),
                            None => "Recording the other screens. Click to stop and save them all".to_string(),
                        };
                        record_button(ui, &format!("Stop rec {}", record_time(r.rec.elapsed())), true).on_hover_text(hint)
                    }
                    None => record_button(ui, "Rec", false)
                        .on_hover_text("Record every screen of this computer, each to its own video (MP4) in the temporary folder"),
                };
                if resp.clicked() {
                    s.record_toggle = true;
                }
            }
            let (label, hint) = if s.controls_hidden {
                ("Keep controls", "Keep these controls shown")
            } else {
                ("Hide controls", "Show only the remote screen. To get the controls back, rest the mouse near the top edge for a second")
            };
            if ui.button(label).on_hover_text(hint).clicked() {
                s.controls_hidden = !s.controls_hidden;
                s.controls_changed = true;
            }
            let (helper_audio, sound, sound_error) = {
                let sh = s.handle.shared.lock().unwrap();
                (sh.helper_audio, sh.sound, sh.sound_error())
            };
            if helper_audio && sound_button(ui, &s.name, sound, sound_error.as_deref()) {
                s.mute_toggled = true;
            }
            let (fs, maximized) = ctx.input(|i| (i.viewport().fullscreen.unwrap_or(false), i.viewport().maximized.unwrap_or(false)));
            let hint = if fs { "Leave full screen" } else { "Show this screen on the whole monitor" };
            if ui.add(egui::Button::new("Full screen").selected(fs)).on_hover_text(hint).clicked() {
                for cmd in fullscreen_commands(fs, maximized, mon.index, &mut s.max_before_fullscreen) {
                    ctx.send_viewport_cmd(cmd);
                }
            }
            if !view_only && ui.button("Ctrl+Alt+Del").clicked() {
                s.handle.send(SessionMsg::Input { event: InputEvent::CtrlAltDel });
            }
            let before = s.quality;
            egui::ComboBox::from_id_salt("colors").selected_text(s.quality.color.short_label()).width(132.0).show_ui(ui, |ui| {
                for c in ColorDepth::ALL {
                    if ui.add(egui::Button::new(c.label()).selected(s.quality.color == c).frame(false)).clicked() {
                        s.quality.color = c;
                    }
                }
            });
            // Every picture setting, in a popup that stays open while sliders move.
            let current = s.quality.matching_preset();
            let button = dropdown_button(ui, current.label()).on_hover_text("Picture quality");
            let helper_video = s.handle.shared.lock().unwrap().helper_video;
            egui::Popup::menu(&button).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                quality_controls(ui, &mut s.quality, helper_video);
            });
            if s.quality != before {
                s.handle.send(SessionMsg::Quality { quality: s.quality });
                s.quality_changed = true;
            }
            egui::ComboBox::from_id_salt("scale").selected_text(s.scale.label()).width(110.0).show_ui(ui, |ui| {
                for m in [ScaleMode::Original, ScaleMode::Fit] {
                    if ui.add(egui::Button::new(m.label()).selected(s.scale == m).frame(false)).clicked() && s.scale != m {
                        s.scale = m;
                        s.scale_changed = true;
                    }
                }
            });
        });
    });
}

/// Speaker button for a computer's sound; true when clicked. Muted = the
/// button is highlighted and the speaker crossed out by a red circle.
fn sound_button(ui: &mut egui::Ui, name: &str, sound: bool, error: Option<&str>) -> bool {
    let hint = match (sound, error) {
        (true, Some(e)) => format!("The sound from {name} can't be played here: {e}"),
        (true, None) => {
            format!("Sound from {name} plays here. Mute it (remembered for this computer)")
        }
        (false, _) => format!("{name} is muted. Play its sound here"),
    };
    let resp = ui
        .add(egui::Button::new("     ").selected(!sound))
        .on_hover_text(hint);
    let color = if sound && error.is_some() {
        AMBER
    } else {
        ui.style()
            .interact_selectable(&resp, !sound)
            .fg_stroke
            .color
    };
    let r = Rect::from_center_size(resp.rect.center(), Vec2::splat(18.0));
    paint_speaker(ui.painter(), r, color);
    if !sound {
        paint_crossed_circle(ui.painter(), r, DANGER);
    }
    resp.clicked()
}

/// A loudspeaker with two sound waves inside `r`.
fn paint_speaker(p: &egui::Painter, r: Rect, color: Color32) {
    let (w, h) = (r.width(), r.height());
    let at = |x: f32, y: f32| r.min + Vec2::new(x * w, y * h);
    let body = vec![
        at(0.12, 0.38),
        at(0.28, 0.38),
        at(0.50, 0.18),
        at(0.50, 0.82),
        at(0.28, 0.62),
        at(0.12, 0.62),
    ];
    p.add(egui::Shape::convex_polygon(body, color, Stroke::NONE));
    let stroke = Stroke::new(1.5, color);
    let c = at(0.50, 0.50);
    for rad in [0.18 * w, 0.32 * w] {
        let pts: Vec<Pos2> = (0..=12)
            .map(|i| {
                let a = -0.3 * std::f32::consts::PI + 0.6 * std::f32::consts::PI * i as f32 / 12.0;
                c + rad * Vec2::new(a.cos(), a.sin())
            })
            .collect();
        p.add(egui::Shape::line(pts, stroke));
    }
}

/// A red "no" sign (circle with a slash) over `r`.
fn paint_crossed_circle(p: &egui::Painter, r: Rect, color: Color32) {
    let c = r.center();
    let rad = r.width() * 0.5;
    let stroke = Stroke::new(1.8, color);
    p.circle_stroke(c, rad, stroke);
    let d = rad * std::f32::consts::FRAC_1_SQRT_2;
    p.line_segment([c + Vec2::new(-d, -d), c + Vec2::new(d, d)], stroke);
}

/// "● Rec" / "● Stop rec m:ss": a button with a red dot before `text`
/// (drawn: the font may lack the glyph), highlighted while recording.
fn record_button(ui: &mut egui::Ui, text: &str, recording: bool) -> egui::Response {
    let resp = ui.add(egui::Button::new(format!("    {text}")).selected(recording));
    let c = Pos2::new(resp.rect.left() + 13.0, resp.rect.center().y);
    ui.painter().circle_filled(c, 4.5, DANGER);
    resp
}

/// A button with a small down arrow (drawn: the font has no arrow glyph).
fn dropdown_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let resp = ui.button(format!("{text}     "));
    let c = Pos2::new(resp.rect.right() - 13.0, resp.rect.center().y);
    let color = ui.style().interact(&resp).fg_stroke.color;
    let tri = vec![
        c + Vec2::new(-4.0, -2.0),
        c + Vec2::new(4.0, -2.0),
        c + Vec2::new(0.0, 3.0),
    ];
    ui.painter()
        .add(egui::Shape::convex_polygon(tri, color, Stroke::NONE));
    resp
}

/// Picture settings of a connection (the quality popup of a screen window).
/// `helper_video`: the remote helper can send video (else it is offered
/// greyed out, and Auto is used).
fn quality_controls(ui: &mut egui::Ui, q: &mut Quality, helper_video: bool) {
    ui.set_min_width(380.0);
    ui.label(RichText::new("Picture quality").strong());
    ui.label(
        RichText::new("Changes apply right away and are remembered for next time.")
            .color(MUTED)
            .size(12.0),
    );
    ui.add_space(4.0);
    let current = q.matching_preset();
    ui.horizontal(|ui| {
        for p in Preset::BUTTONS {
            if ui
                .add(egui::Button::new(p.label()).selected(current == p))
                .on_hover_text(p.hint())
                .clicked()
            {
                *q = q.with_preset(p);
            }
        }
    });
    ui.label(
        RichText::new(q.matching_preset().hint())
            .color(MUTED)
            .size(12.0),
    );
    ui.add_space(6.0);
    egui::Grid::new("quality").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
        ui.label("Picture size");
        ui.add(egui::Slider::new(&mut q.scale_pct, 25..=100).suffix(" %"));
        ui.end_row();
        ui.label("Pictures per second");
        ui.vertical(|ui| {
            ui.checkbox(&mut q.auto_fps, "Automatic")
                .on_hover_text("Starts at 10 a second and goes faster only while the remote computer and the link keep up, so clicks and keys stay quick");
            let label = if q.auto_fps { "at most" } else { "always up to" };
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).color(MUTED).size(12.0));
                ui.add(egui::Slider::new(&mut q.max_fps, 1..=30));
            });
        });
        ui.end_row();
        ui.label("Compression");
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Pictures").color(MUTED).size(12.0));
                for c in [Codec::Auto, Codec::Jpeg, Codec::Png] {
                    ui.radio_value(&mut q.codec, c, c.label()).on_hover_text(c.hint());
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Video").color(MUTED).size(12.0));
                let video = ui
                    .add_enabled_ui(helper_video, |ui| ui.radio_value(&mut q.codec, Codec::Video, Codec::Video.label()))
                    .inner;
                if helper_video {
                    video.on_hover_text(Codec::Video.hint());
                } else {
                    video.on_disabled_hover_text("The Farlink host on this computer is too old for video: it updates itself with the server");
                }
            });
        });
        ui.end_row();
        if q.codec != Codec::Png {
            ui.label(match q.codec {
                Codec::Auto => "Photo quality",
                Codec::Video => "Video quality",
                _ => "JPEG quality",
            });
            ui.add(egui::Slider::new(&mut q.jpeg_quality, 10..=95));
            ui.end_row();
        }
    });
    let note = match q.codec {
        Codec::Video if !helper_video => {
            "This computer's Farlink host can't send video yet: Auto is used meanwhile."
        }
        Codec::Video => {
            "Video while things move (much less data for scrolling, video, dragging windows); what stops moving is sent again lossless. Remembered for this computer."
        }
        _ => {
            "Auto sends text and windows lossless and photos/video as JPEG, then sharpens them once they stop moving. The compression is remembered for this computer."
        }
    };
    ui.label(RichText::new(note).color(MUTED).size(12.0));
}

/// Commands for the "Full screen" button of a screen window that is now in
/// full screen (`fs`) or maximised. GNOME ignores "leave full screen" for a
/// window that is also maximised, so a maximised window is un-maximised first
/// and maximised again when it leaves full screen.
fn fullscreen_commands(
    fs: bool,
    maximized: bool,
    index: u8,
    max_before: &mut HashSet<u8>,
) -> Vec<ViewportCommand> {
    if fs {
        let mut cmds = vec![ViewportCommand::Fullscreen(false)];
        if max_before.remove(&index) {
            cmds.push(ViewportCommand::Maximized(true));
        }
        cmds
    } else if maximized {
        max_before.insert(index);
        vec![
            ViewportCommand::Maximized(false),
            ViewportCommand::Fullscreen(true),
        ]
    } else {
        max_before.remove(&index);
        vec![ViewportCommand::Fullscreen(true)]
    }
}

/// Height of a screen window's controls.
const BAR_HEIGHT: f32 = 36.0;
/// Hidden controls come back after the mouse rests this long...
const REVEAL_AFTER: Duration = Duration::from_secs(1);
/// ...in the top part of the window this big (share of its height)...
const REVEAL_EDGE: f32 = 0.03;
/// ...but never thinner than this (points).
const REVEAL_EDGE_MIN: f32 = 4.0;

/// Hidden controls of one screen window, brought back by resting the mouse
/// at the top edge for [`REVEAL_AFTER`]; they go again when it moves away.
#[derive(Default, Debug)]
struct Reveal {
    at_top_since: Option<Instant>,
    shown: bool,
    /// Last mouse height seen in the window.
    last_y: Option<f32>,
    /// The mouse left through the top: it is on the window's title bar
    /// (the app sees no mouse there), which counts as the top edge.
    on_title: bool,
}

/// Leaving the window this close to its top means going onto the title bar (points).
const TITLE_EXIT: f32 = 60.0;

impl Reveal {
    /// `y`: mouse height in the window (`None`: outside it); `height`: the
    /// window's height; `popup`: a menu of the controls is open (they stay
    /// while it is).
    fn step(&mut self, y: Option<f32>, height: f32, popup: bool, now: Instant) {
        let edge = (height * REVEAL_EDGE).max(REVEAL_EDGE_MIN);
        match y {
            Some(_) => self.on_title = false,
            None => self.on_title |= self.last_y.is_some_and(|l| l <= TITLE_EXIT),
        }
        self.last_y = y;
        if self.shown {
            if !popup && !self.on_title && !y.is_some_and(|y| y <= BAR_HEIGHT + 12.0) {
                *self = Reveal::default();
            }
        } else if self.on_title || y.is_some_and(|y| y <= edge) {
            let since = *self.at_top_since.get_or_insert(now);
            self.shown = now.duration_since(since) >= REVEAL_AFTER;
        } else {
            self.at_top_since = None;
        }
    }

    /// How long until the controls are due to show (to look again then).
    fn wait(&self, now: Instant) -> Option<Duration> {
        let since = self.at_top_since.filter(|_| !self.shown)?;
        Some(REVEAL_AFTER.saturating_sub(now.duration_since(since)) + Duration::from_millis(10))
    }
}

/// The part of `visible` not covered by controls shown over the picture
/// (clicks there are for the controls, not the remote computer).
fn below(visible: Rect, overlay: Option<Rect>) -> Rect {
    match overlay {
        Some(bar) => Rect::from_min_max(
            Pos2::new(visible.min.x, visible.min.y.max(bar.max.y)),
            visible.max,
        ),
        None => visible,
    }
}

/// Window size (in points) showing a remote screen at its original size,
/// limited to the local screen.
fn original_window_size(mon: &MonitorInfo, ppp: f32, screen: Option<Vec2>, bar: bool) -> Vec2 {
    let bar = if bar { BAR_HEIGHT } else { 0.0 };
    let mut size = Vec2::new(
        mon.width.max(1) as f32 / ppp,
        mon.height.max(1) as f32 / ppp + bar,
    );
    if let Some(sc) = screen {
        size = size.min(Vec2::new(sc.x, sc.y - 60.0));
    }
    size.max(Vec2::new(320.0, 200.0)).round()
}

/// Move a rect onto whole physical pixels so a 1:1 picture stays sharp.
fn snap_rect(r: Rect, ppp: f32) -> Rect {
    let min = Pos2::new((r.min.x * ppp).round() / ppp, (r.min.y * ppp).round() / ppp);
    Rect::from_min_size(min, r.size())
}

/// Draw a remote screen in `rect` (only `visible` of it on screen) and send
/// this frame's input to the remote computer.
#[allow(clippy::too_many_arguments)]
fn screen_picture(
    ui: &mut egui::Ui,
    s: &mut OpenSession,
    mon: &MonitorInfo,
    tex: egui::TextureId,
    rect: Rect,
    visible: Rect,
    hovering: bool,
    view_only: bool,
) {
    let ctx = ui.ctx().clone();
    ui.painter().image(
        tex,
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
    let local = ctx
        .pointer_hover_pos()
        .filter(|p| hovering && !view_only && rect.contains(*p) && visible.contains(*p));
    if local.is_some() {
        // Our own pointer is hidden: the remote one is drawn instead.
        ctx.set_cursor_icon(egui::CursorIcon::None);
    }
    draw_remote_pointer(ui, s, mon, rect, visible, local);
    if hovering
        && ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::PointerMoved(_)
                        | egui::Event::PointerButton { .. }
                        | egui::Event::MouseWheel { .. }
                )
            })
        })
    {
        s.mouse_used = Some(Instant::now());
    }
    if view_only {
        return;
    }
    let focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
    hold_keyboard(s, mon.index, focused, local.is_some());
    let (events, mods) = ctx.input(|i| (i.events.clone(), i.modifiers));
    // Text copied here reaches the remote clipboard before the keys that
    // paste it: on Ctrl+V, and when this window gets the keyboard (so the
    // remote right-click "Paste" works too).
    if focused
        && s.focused.insert(mon.index)
        && let Some(text) = crate::clipboard::system_get()
    {
        s.handle.send_clipboard(&text);
    } else if !focused {
        s.focused.remove(&mon.index);
    }
    if focused {
        for ev in &events {
            if let egui::Event::Paste(text) = ev {
                s.handle.send_clipboard(text);
            }
        }
    }
    // Alt+Tab & co. for the remote computer: while Alt is held the keys come
    // from the grab (see crate::keygrab), not from here.
    if let Some(held) = s.alt_grab.as_ref().and_then(|g| g.finished()) {
        s.alt_grab = None;
        // Alt is still down over there: let go of it as soon as egui has.
        s.mods = egui::Modifiers {
            alt: true,
            shift: held.shift,
            ctrl: held.ctrl,
            ..s.mods
        };
    }
    let grabbed = s.alt_grab.is_some();
    let alt_pressed =
        focused && !grabbed && s.hold.is_none() && mods.alt && !s.mods.alt && local.is_some();
    if let Some(m) = s.hold.as_ref().and_then(|(_, h)| h.meta_down()) {
        s.meta = m;
    }
    for ev in map_events(
        &events,
        rect,
        visible,
        mon.index,
        &mut s.mods,
        &mut s.meta,
        mods,
        focused && !grabbed,
    ) {
        match ev {
            InputEvent::Scroll { dx, dy } => {
                if !hovering {
                    continue;
                }
                s.scroll_acc += Vec2::new(dx, dy);
                let (sx, sy) = (s.scroll_acc.x.trunc(), s.scroll_acc.y.trunc());
                if sx != 0.0 || sy != 0.0 {
                    s.scroll_acc -= Vec2::new(sx, sy);
                    s.handle.send(SessionMsg::Input {
                        event: InputEvent::Scroll { dx: sx, dy: sy },
                    });
                }
            }
            other => s.handle.send(SessionMsg::Input { event: other }),
        }
    }
    if alt_pressed {
        let held = crate::keygrab::Held {
            shift: s.mods.shift,
            ctrl: s.mods.ctrl,
        };
        s.alt_grab = crate::keygrab::AltGrab::start(s.handle.input_sender(), held);
    }
    if s.alt_grab.is_some() {
        // Look again for the grab's end (nothing else wakes the window then).
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

/// How long the holding window may seem unfocused before the keyboard is
/// given back: grabbing it moves the focus out and in again at once.
const HOLD_FOCUS_BLIP: Duration = Duration::from_millis(300);

/// The keyboard goes to the remote computer while the mouse is on this
/// window's picture (control mode, window focused): see
/// [`crate::keygrab::KeyboardHold`]. Moving the mouse off the picture gives
/// it back.
fn hold_keyboard(s: &mut OpenSession, mon: u8, focused: bool, on_picture: bool) {
    let owns = s.hold.as_ref().is_some_and(|(m, _)| *m == mon);
    if owns {
        if focused {
            s.hold_unfocused = None;
        } else if s.hold_unfocused.is_none() {
            s.hold_unfocused = Some(Instant::now());
        }
    }
    let blip = s
        .hold_unfocused
        .is_some_and(|t| t.elapsed() < HOLD_FOCUS_BLIP);
    let want = on_picture && (focused || (owns && blip));
    if !on_picture && s.hold_failed == Some(mon) {
        s.hold_failed = None;
    }
    if owns && !want {
        s.release_hold();
    } else if want && !owns && focused && s.alt_grab.is_none() && s.hold_failed != Some(mon) {
        s.release_hold();
        match crate::keygrab::KeyboardHold::start(x_display(), s.handle.input_sender()) {
            Some(h) => s.hold = Some((mon, h)),
            None => s.hold_failed = Some(mon),
        }
    }
    if s.hold.as_ref().is_some_and(|(m, _)| *m == mon) {
        s.hold_seen = true;
    }
}

/// winit's X display (Linux), for holding the keyboard: set by
/// [`remember_display`] at the start of every frame.
static X_DISPLAY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn x_display() -> Option<usize> {
    Some(X_DISPLAY.load(std::sync::atomic::Ordering::Relaxed)).filter(|d| *d != 0)
}

fn remember_display(frame: &eframe::Frame) {
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    if let Ok(h) = frame.display_handle()
        && let RawDisplayHandle::Xlib(x) = h.as_raw()
        && let Some(d) = x.display
    {
        X_DISPLAY.store(d.as_ptr() as usize, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Draw the remote pointer, if the helper sends it separately (otherwise it
/// is part of the picture). While the mouse is over the picture in control
/// mode it is drawn right where the local mouse is, so it moves with no
/// delay at all; otherwise where the remote computer says it is.
fn draw_remote_pointer(
    ui: &egui::Ui,
    s: &OpenSession,
    mon: &MonitorInfo,
    rect: Rect,
    visible: Rect,
    local: Option<Pos2>,
) {
    let Some((rx, ry, shape)) = s.remote_pointer else {
        return;
    };
    let Some((tex, [w, h, hx, hy])) = s.pointer_textures.get(&shape) else {
        return;
    };
    let at = match local {
        Some(p) => p,
        None => {
            let (lx, ly) = (rx - mon.x, ry - mon.y);
            if lx < 0 || ly < 0 || lx >= mon.width as i32 || ly >= mon.height as i32 {
                return; // on another screen
            }
            rect.min
                + Vec2::new(
                    lx as f32 / mon.width.max(1) as f32 * rect.width(),
                    ly as f32 / mon.height.max(1) as f32 * rect.height(),
                )
        }
    };
    // Same size as on the remote screen, whatever the picture's scale.
    let ppp = ui.ctx().pixels_per_point();
    let size = Vec2::new(*w as f32, *h as f32) / ppp;
    let min = at - Vec2::new(*hx as f32, *hy as f32) / ppp;
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    ui.painter().with_clip_rect(visible).image(
        tex.id(),
        Rect::from_min_size(min, size),
        uv,
        Color32::WHITE,
    );
}

impl eframe::App for ViewerApp {
    /// Before every `ui`, and alone while the window is covered or minimised.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_in_use(ctx);
        self.release_memory(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        remember_display(frame);
        self.size_main_window(&ctx);
        self.tray_step(&ctx);
        self.poll_jobs(&ctx);
        self.preview_step(&ctx);
        if self.signed_in()
            && !self.demo
            && self
                .last_refresh
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
        {
            self.refresh(&ctx);
        }
        if self.signed_in() || !self.sessions.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        for s in &mut self.sessions {
            s.update_textures(&ctx);
        }
        // Hidden switch for checking the file browser's look in a screenshot.
        if self.opts.screenshot.is_some()
            && std::env::var_os("FARLINK_SHOT_SHELL").is_some()
            && !self.sessions.is_empty()
        {
            // A few commands once the (local, demo) shell answered.
            let s = &mut self.sessions[0];
            let (ready, ran) = {
                let sh = s.handle.shared.lock().unwrap();
                (
                    sh.shell.cwd.is_some() && sh.shell.running.is_none(),
                    sh.shell.parts.len(),
                )
            };
            if ready && ran == 0 {
                s.handle.shell_run("uname -sr; echo; ls / | head -5");
            } else if ready && ran <= 2 {
                s.handle.shell_run("cat /no/such/file");
            }
            shell_window(ui, s);
            self.screenshot_step(&ctx);
            return;
        }
        if self.opts.screenshot.is_some()
            && std::env::var_os("FARLINK_SHOT_FILES").is_some()
            && !self.sessions.is_empty()
        {
            files_window(ui, &mut self.sessions[0]);
            self.screenshot_step(&ctx);
            return;
        }
        self.drop_ended_sessions();
        self.bottom_bar(ui);
        if self.signed_in() || self.demo {
            self.machine_list(ui);
        }
        self.central(ui);
        self.rename_dialog(&ctx);
        self.power_dialog(&ctx);
        self.uninstall_dialog(&ctx);
        self.ups_test_dialog(&ctx);
        self.notes_window(&ctx);
        self.tags_window(&ctx);
        self.monitor_windows(&ctx);
        self.screenshot_step(&ctx);
        self.restart_when_idle(&ctx);
    }
}

impl ViewerApp {
    /// Notes for this frame whether someone uses the app: a window has the
    /// focus, or the mouse just moved over a remote picture.
    fn update_in_use(&self, ctx: &egui::Context) {
        // Holding the keyboard for a remote computer can take the focus away
        // for a moment: still in use.
        let used = any_window_focused(ctx)
            || self.sessions.iter().any(|s| {
                s.hold.is_some()
                    || s.alt_grab.is_some()
                    || s.mouse_used.is_some_and(|t| t.elapsed() < MOUSE_USE)
            });
        note_in_use(ctx, used);
    }

    /// Memory of closed connections goes back to the system
    /// ([`crate::memory`]), on its own thread.
    fn release_memory(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if self.memory.step(self.sessions.len(), self.hidden, now) {
            std::thread::spawn(crate::memory::release);
        }
        if let Some(wait) = self.memory.wait(now) {
            ctx.request_repaint_after(wait);
        }
    }

    /// Users rarely restart an app that lives in the tray: start an
    /// installed update by itself once Farlink is not in use, the same way
    /// it was (hidden in the tray or shown).
    fn restart_when_idle(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| !i.events.is_empty() || i.pointer.any_down()) {
            self.last_input = Instant::now();
        }
        if self.demo || !self.cfg.auto_update || QUITTING.load(Ordering::SeqCst) {
            return;
        }
        let busy = !self.sessions.is_empty()
            || self.renaming.is_some()
            || self.notes_edit.is_some()
            || self.tags_edit.is_some();
        if let Some(v) = self.updater.pending()
            && restart_for_update(true, busy, self.hidden, self.last_input.elapsed())
        {
            log::info!("restarting into farlink {v}");
            restart_app(ctx, self.hidden);
        }
    }
}

// ------------------------------------------------------------------ screenshots of a screen

/// Saves one remote screen as a PNG in the temporary folder (`/tmp` on Linux,
/// `%TEMP%` on Windows) and returns its path. Never overwrites a file.
fn save_screenshot(frame: &Frame, machine: &str, screen: &str) -> anyhow::Result<PathBuf> {
    let path = new_temp_file(machine, screen, "png");
    image::save_buffer(
        &path,
        &frame.rgba,
        frame.width,
        frame.height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(path)
}

/// A file name for a screenshot or recording of `screen` in the temporary
/// folder that isn't taken yet.
fn new_temp_file(machine: &str, screen: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir();
    let base = screenshot_name(machine, screen, crate::util::now_secs());
    let mut path = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base}-{n}.{ext}"));
        n += 1;
    }
    path
}

/// What to say once a recording is finished.
fn recording_saved(r: anyhow::Result<PathBuf>) -> String {
    match r {
        Ok(path) => format!("Recording saved: {}", path.display()),
        Err(e) => format!("Recording failed: {e:#}"),
    }
}

/// "1:05" / "1:02:03": how long a recording has run.
fn record_time(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `farlink-<computer>-<screen>-YYYY-MM-DD_HH-MM-SS` (UTC), with only
/// characters that are safe in file names on every system.
fn screenshot_name(machine: &str, screen: &str, secs: u64) -> String {
    let clean = |s: &str| -> String {
        let t: String = s
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let t = t
            .split('-')
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        t.chars().take(40).collect()
    };
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days since 1970-01-01 → civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if mo <= 2 { 1 } else { 0 };
    let mut parts = vec!["farlink".to_string()];
    parts.extend(
        [clean(machine), clean(screen)]
            .into_iter()
            .filter(|p| !p.is_empty()),
    );
    format!(
        "{}-{y:04}-{mo:02}-{d:02}_{:02}-{:02}-{:02}",
        parts.join("-"),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ------------------------------------------------------------------ widgets

/// "Picture on its way" over a screen preview, kept quiet on purpose: a faint
/// light sweep across the screen and a small ring of dots slowly turning.
fn loading_animation(painter: &egui::Painter, r: Rect, t: f32) {
    let glow = |a: f32| {
        Color32::from_rgba_unmultiplied(
            ACCENT.r(),
            ACCENT.g(),
            ACCENT.b(),
            (a.clamp(0.0, 1.0) * 255.0) as u8,
        )
    };
    // Sweep: a slanted band moving left to right every 2.6 s.
    let band = (r.width() * 0.4).max(30.0);
    let slant = r.height() * 0.35;
    let phase = (t / 2.6).fract();
    let x = r.left() - band - slant + phase * (r.width() + 2.0 * band + 2.0 * slant);
    let mut mesh = egui::Mesh::default();
    for (dx, a) in [(0.0, 0.0), (band * 0.5, 0.06), (band, 0.0)] {
        mesh.colored_vertex(Pos2::new(x + dx + slant, r.top()), glow(a));
        mesh.colored_vertex(Pos2::new(x + dx, r.bottom()), glow(a));
    }
    for i in [0u32, 2] {
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i + 1, i + 2, i + 3);
    }
    painter.add(egui::Shape::mesh(mesh));
    // Centre: 10 small dots, a dimly brighter head going round every 1.6 s.
    let c = r.center();
    let radius = (r.width().min(r.height()) * 0.08).clamp(7.0, 16.0);
    let head = t / 1.6 * std::f32::consts::TAU;
    for k in 0..10 {
        let behind = k as f32 / 10.0;
        let p = c + Vec2::angled(head - behind * std::f32::consts::TAU) * radius;
        let fade = 1.0 - behind;
        painter.circle_filled(p, (radius * 0.12).max(1.3), glow(0.12 + 0.43 * fade * fade));
    }
}

/// Small "● text" for the status bar, painted as one piece so it reads the
/// same inside right-to-left rows.
fn status_text(ui: &mut egui::Ui, dot: Color32, text: &str) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(12.0), MUTED);
    let size = Vec2::new(
        14.0 + galley.size().x,
        ui.available_height().max(galley.size().y),
    );
    let (r, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .circle_filled(Pos2::new(r.min.x + 4.0, r.center().y), 3.5, dot);
    ui.painter().galley(
        Pos2::new(r.min.x + 14.0, r.center().y - galley.size().y / 2.0),
        galley,
        MUTED,
    );
    resp
}

/// Small text in the status bar (with `sense` click: a link, underlined on
/// hover), centred on the bar's whole height so every piece lines up.
/// `chevron` adds a painted ▾ after it (fonts lack that glyph).
fn bar_text(
    ui: &mut egui::Ui,
    text: &str,
    color: Color32,
    chevron: bool,
    sense: Sense,
) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(12.0), color);
    let extra = if chevron { 14.0 } else { 0.0 };
    let size = Vec2::new(
        galley.size().x + extra,
        ui.available_height().max(galley.size().y),
    );
    let (r, resp) = ui.allocate_exact_size(size, sense);
    let resp = if sense.senses_click() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let top = Pos2::new(r.min.x, r.center().y - galley.size().y / 2.0);
    let text_w = galley.size().x;
    let bottom = top.y + galley.size().y;
    ui.painter().galley(top, galley, color);
    if sense.senses_click() && resp.hovered() {
        ui.painter().line_segment(
            [
                Pos2::new(r.min.x, bottom - 1.0),
                Pos2::new(r.min.x + text_w, bottom - 1.0),
            ],
            Stroke::new(1.0, color),
        );
    }
    if chevron {
        let c = Pos2::new(r.min.x + text_w + 8.0, r.center().y + 1.0);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                c + Vec2::new(-4.0, -2.5),
                c + Vec2::new(4.0, -2.5),
                c + Vec2::new(0.0, 2.5),
            ],
            color,
            Stroke::NONE,
        ));
    }
    resp
}

/// A check mark filling `r`.
fn paint_check(p: &egui::Painter, r: Rect, color: Color32) {
    let s = Stroke::new(1.8, color);
    let a = Pos2::new(r.left(), r.top() + r.height() * 0.55);
    let b = Pos2::new(r.left() + r.width() * 0.38, r.bottom() - r.height() * 0.1);
    p.line_segment([a, b], s);
    p.line_segment([b, Pos2::new(r.right(), r.top() + r.height() * 0.15)], s);
}

fn pill(ui: &mut egui::Ui, c: Color32, text: &str) {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, c.linear_multiply(0.6)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).color(c));
        });
}

fn badge(ui: &mut egui::Ui, view_only: bool) {
    if view_only {
        pill(ui, AMBER, "View only")
    } else {
        pill(ui, ACCENT, "Control")
    }
}

/// "View only" switch inside an open connection. Locked view-only links show
/// a plain badge instead. Returns the new choice when clicked.
fn view_only_toggle(ui: &mut egui::Ui, view_only: bool, locked: bool) -> Option<bool> {
    if locked {
        pill(ui, AMBER, "View only (link)");
        return None;
    }
    let (color, text) = if view_only {
        (AMBER, "View only: on")
    } else {
        (ACCENT, "View only: off")
    };
    let b = egui::Button::new(RichText::new(text).size(12.5).color(color))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.6)))
        .corner_radius(CornerRadius::same(10));
    let hint = if view_only {
        "Click to control mouse and keyboard again"
    } else {
        "Click to only watch (mouse and keyboard stay yours)"
    };
    ui.add(b)
        .on_hover_text(hint)
        .clicked()
        .then_some(!view_only)
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(primary(text))
}

/// The green main-action button, for `ui.add_enabled`.
fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text)
            .size(15.0)
            .strong()
            .color(Color32::from_rgb(6, 32, 25)),
    )
    .fill(ACCENT)
    .min_size(Vec2::new(130.0, 34.0))
}

/// The activity history of one computer, as fetched.
struct HistoryState {
    machine: String,
    view: Option<crate::activity_history::HistoryView>,
    error: Option<String>,
    /// When it was last asked for.
    at: Instant,
}

/// The history of the selected computer is asked for again this often.
const HISTORY_REFRESH: Duration = Duration::from_secs(300);
/// Days shown when "Day by day" is open, until "Show all" is clicked.
const HISTORY_MONTH: usize = 31;

/// The history card: the average day as one red-hot bar from 06:00 to
/// 06:00 (click: day by day below), the quietest two hours, and the days.
fn history_card_ui(
    ui: &mut egui::Ui,
    view: Option<&crate::activity_history::HistoryView>,
    error: Option<&str>,
    open: &mut bool,
    all: &mut bool,
) {
    use crate::activity_history::{HistoryView, SLOTS_PER_DAY};
    card(ui, f32::INFINITY, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("When it is used").size(16.0).strong());
            if let Some(v) = view.filter(|v| !v.days.is_empty()) {
                let n = v.days.len();
                ui.label(
                    RichText::new(format!(
                        "average of {n} day{} · its clock ({}) · {:02}:00 to {:02}:00",
                        if n == 1 { "" } else { "s" },
                        v.zone(),
                        v.day_starts_at,
                        v.day_starts_at
                    ))
                    .color(MUTED),
                );
            }
        });
        let Some(v) = view else {
            match error {
                Some(e) => ui.label(RichText::new(e).color(MUTED)),
                None => {
                    ui.horizontal(|ui| {
                        spinner(ui);
                        ui.label(RichText::new("Loading...").color(MUTED));
                    })
                    .response
                }
            };
            return;
        };
        if v.days.is_empty() {
            ui.label(
                RichText::new(
                    "Nothing recorded yet. Its Farlink host reports mouse and keyboard use every 10 minutes \
                     (your own administrator sessions don't count, people's do).",
                )
                .color(MUTED),
            );
            return;
        }
        let max = v.profile_max();
        let profile = activity_strip(
            ui,
            30.0,
            |i| v.profile.get(i).copied().unwrap_or(0.0),
            max,
            |i| {
                format!(
                    "{}–{} · on average {}\nClick to see every day",
                    HistoryView::slot_time(i),
                    HistoryView::slot_time((i + 1) % SLOTS_PER_DAY),
                    use_text(v.profile.get(i).copied().unwrap_or(0.0))
                )
            },
        );
        if profile.clicked() {
            *open = !*open;
        }
        hour_marks(ui, v.day_starts_at);
        ui.horizontal(|ui| {
            match v.quietest_text() {
                Some(q) => {
                    ui.label(
                        RichText::new(format!("Quietest 2 hours: {q}"))
                            .color(ACCENT)
                            .strong(),
                    );
                    ui.label(RichText::new("a good time for maintenance").color(MUTED));
                }
                None => {
                    ui.label(RichText::new("No mouse or keyboard use recorded.").color(MUTED));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let text = if *open { "Hide days" } else { "Day by day" };
                if ui.button(text).clicked() {
                    *open = !*open;
                }
            });
        });
        if !*open {
            return;
        }
        ui.add_space(6.0);
        let dmax = v.days_max() as f32;
        let shown = if *all {
            v.days.len()
        } else {
            v.days.len().min(HISTORY_MONTH)
        };
        for d in &v.days[..shown] {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (r, _) = ui.allocate_exact_size(Vec2::new(118.0, 14.0), Sense::hover());
                let weekend = d.weekday == "Sat" || d.weekday == "Sun";
                ui.painter().text(
                    r.left_center(),
                    egui::Align2::LEFT_CENTER,
                    format!("{} {}", d.weekday, d.date),
                    egui::FontId::monospace(11.0),
                    if weekend { AMBER } else { MUTED },
                );
                activity_strip(
                    ui,
                    14.0,
                    |i| d.slots.get(i).copied().unwrap_or(0) as f32,
                    dmax,
                    |i| {
                        format!(
                            "{} {} {}–{} · {}",
                            d.weekday,
                            d.date,
                            HistoryView::slot_time(i),
                            HistoryView::slot_time((i + 1) % SLOTS_PER_DAY),
                            use_text(d.slots.get(i).copied().unwrap_or(0) as f32)
                        )
                    },
                );
            });
        }
        if v.days.len() > HISTORY_MONTH {
            let text = if *all {
                "Only the last month".to_string()
            } else {
                format!("Show all {} days", v.days.len())
            };
            if ui.button(text).clicked() {
                *all = !*all;
            }
        }
    });
}

/// "no use" or "activity 120" (key presses + 5 per screen height of mouse).
fn use_text(score: f32) -> String {
    if score <= 0.0 {
        "no use".into()
    } else {
        format!("activity {score:.0}")
    }
}

/// One day as a bar: a slot per [`crate::activity::SLOT_SECS`], black (no
/// use) to red (the busiest, `max`), like the OS icon tile. Hover names the slot.
fn activity_strip(
    ui: &mut egui::Ui,
    height: f32,
    value: impl Fn(usize) -> f32,
    max: f32,
    hover: impl Fn(usize) -> String,
) -> egui::Response {
    use crate::activity_history::{SLOTS_PER_DAY, level};
    let w = ui.available_width().max(50.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, height), Sense::click());
    let p = ui.painter();
    let rgb = |l: f32| {
        let [r, g, b] = crate::activity::activity_rgb(l);
        Color32::from_rgb(r, g, b)
    };
    p.rect_filled(rect, CornerRadius::same(3), rgb(0.0));
    let sw = w / SLOTS_PER_DAY as f32;
    for i in 0..SLOTS_PER_DAY {
        let v = value(i);
        if v > 0.0 {
            let x = rect.left() + i as f32 * sw;
            let r = Rect::from_min_max(
                egui::pos2(x, rect.top()),
                egui::pos2(x + sw + 0.5, rect.bottom()),
            );
            p.rect_filled(r.intersect(rect), CornerRadius::ZERO, rgb(level(v, max)));
        }
    }
    p.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0, LINE),
        egui::StrokeKind::Outside,
    );
    let Some(pos) = resp.hover_pos() else {
        return resp;
    };
    let i = (((pos.x - rect.left()) / sw).floor().max(0.0) as usize).min(SLOTS_PER_DAY - 1);
    let x = rect.left() + i as f32 * sw;
    p.rect_stroke(
        Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(x + sw, rect.bottom())),
        CornerRadius::ZERO,
        Stroke::new(1.0, TEXT),
        egui::StrokeKind::Outside,
    );
    let text = hover(i);
    resp.on_hover_text(text)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Hour labels under a day bar: every 3 hours from the day's start.
fn hour_marks(ui: &mut egui::Ui, start_hour: u32) {
    let w = ui.available_width().max(50.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 14.0), Sense::hover());
    let p = ui.painter();
    for k in 0..=8u32 {
        let x = rect.left() + w * k as f32 / 8.0;
        let align = match k {
            0 => egui::Align2::LEFT_TOP,
            8 => egui::Align2::RIGHT_TOP,
            _ => egui::Align2::CENTER_TOP,
        };
        p.text(
            egui::pos2(x, rect.top()),
            align,
            format!("{:02}", (start_hour + 3 * k) % 24),
            egui::FontId::proportional(11.0),
            MUTED,
        );
    }
}

fn card(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            if width.is_finite() {
                ui.set_max_width(width);
            } else {
                ui.set_width(ui.available_width());
            }
            add(ui);
        });
}

/// Small drawn operating-system mark (simple shapes, no logos) on a rounded
/// tile; `fill` = the tile's colour (the computer's activity), else neutral.
fn os_glyph(ui: &mut egui::Ui, os: &str, size: f32, fill: Option<Color32>) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_os_glyph(ui.painter(), r, os, fill);
    resp
}

/// An arc of a circle, `a0` to `a1` (radians, clockwise from the right).
fn paint_arc(p: &egui::Painter, c: Pos2, radius: f32, a0: f32, a1: f32, stroke: Stroke) {
    let n = ((a1 - a0).abs() * radius / 2.0).ceil().max(4.0) as usize;
    let points = (0..=n)
        .map(|i| c + Vec2::angled(a0 + (a1 - a0) * i as f32 / n as f32) * radius)
        .collect();
    p.add(egui::Shape::line(points, stroke));
}

/// Points around a rounded rectangle (clockwise from the top-left corner).
fn rounded_rect_points(r: Rect, radius: f32) -> Vec<Pos2> {
    let rad = radius.min(r.width() / 2.0).min(r.height() / 2.0);
    let corners = [
        (
            Pos2::new(r.left() + rad, r.top() + rad),
            std::f32::consts::PI,
        ),
        (
            Pos2::new(r.right() - rad, r.top() + rad),
            -std::f32::consts::FRAC_PI_2,
        ),
        (Pos2::new(r.right() - rad, r.bottom() - rad), 0.0),
        (
            Pos2::new(r.left() + rad, r.bottom() - rad),
            std::f32::consts::FRAC_PI_2,
        ),
    ];
    let steps = 8;
    let mut points = Vec::with_capacity(4 * (steps + 1));
    for (c, a0) in corners {
        for i in 0..=steps {
            let a = a0 + std::f32::consts::FRAC_PI_2 * i as f32 / steps as f32;
            points.push(c + Vec2::angled(a) * rad);
        }
    }
    points
}

/// A rounded rectangle filled top to bottom from `top` to `bottom`.
fn paint_gradient_rect(p: &egui::Painter, r: Rect, radius: f32, top: Color32, bottom: Color32) {
    let mut mesh = egui::Mesh::default();
    let at = |y: f32| top.lerp_to_gamma(bottom, ((y - r.top()) / r.height()).clamp(0.0, 1.0));
    mesh.colored_vertex(r.center(), at(r.center().y));
    let points = rounded_rect_points(r, radius);
    for q in &points {
        mesh.colored_vertex(*q, at(q.y));
    }
    let n = points.len() as u32;
    for i in 0..n {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % n);
    }
    p.add(egui::Shape::mesh(mesh));
}

/// The system icon: a glossy tile in the computer's activity colour (black =
/// nobody at it, red = busy; neutral when offline) that glows red as it gets
/// busier, with a white mark for the system on it. Marks are one colour on
/// purpose: brand colours (blue panes, an orange disc) fought the black → red
/// tiles.
fn paint_os_glyph(p: &egui::Painter, r: Rect, os: &str, fill: Option<Color32>) {
    paint_glyph(p, r, Some(os), fill);
}

/// The Users tab's icon: the same tile as a computer's system icon with a
/// person on it; `fill` = their access (`user_fill`), else neutral.
fn paint_user_glyph(p: &egui::Painter, r: Rect, fill: Option<Color32>) {
    paint_glyph(p, r, None, fill);
}

/// A glossy tile with a white mark: the system `os`, or a person (`None`).
fn paint_glyph(p: &egui::Painter, r: Rect, os: Option<&str>, fill: Option<Color32>) {
    let size = r.width();
    let o = os.map(str::to_lowercase);
    let radius = size * 0.26;
    let round = CornerRadius::same(radius as u8);
    let base = fill.unwrap_or(PANEL2);
    // 0 = black (idle) … 1 = red (busy), from the activity colour's red
    // (computers only: a user's tile colour is their access).
    let heat = match o {
        Some(_) => fill.map_or(0.0, |c| ((c.r() as f32 - 14.0) / 226.0).clamp(0.0, 1.0)),
        None => 0.0,
    };

    // A soft red halo around busy computers.
    if heat > 0.05 {
        for k in 1..=4 {
            let spread = k as f32 * size * 0.035;
            p.rect_filled(
                r.expand(spread),
                CornerRadius::same((radius + spread) as u8),
                Color32::from_rgba_unmultiplied(255, 40, 30, (heat * 34.0 / k as f32) as u8),
            );
        }
    }
    // Lighter at the top, darker at the bottom: a glossy tile.
    p.rect_filled(r, round, base);
    paint_gradient_rect(
        p,
        r.shrink(0.5),
        radius,
        base.lerp_to_gamma(Color32::WHITE, 0.16 + 0.06 * heat),
        base.lerp_to_gamma(Color32::BLACK, 0.35),
    );
    // A shine across the upper half.
    let shine = Rect::from_min_max(
        r.min + Vec2::splat(size * 0.06),
        Pos2::new(r.right() - size * 0.06, r.center().y),
    );
    paint_gradient_rect(
        p,
        shine,
        radius * 0.8,
        Color32::from_white_alpha(if fill.is_some() { 22 } else { 10 }),
        Color32::TRANSPARENT,
    );
    // Hairline border, brighter along the top edge.
    p.rect_stroke(
        r,
        round,
        Stroke::new(
            1.0,
            if heat > 0.05 {
                Color32::from_rgba_unmultiplied(255, 140, 120, (40.0 + 60.0 * heat) as u8)
            } else {
                Color32::from_white_alpha(if fill.is_some() { 34 } else { 16 })
            },
        ),
        StrokeKind::Inside,
    );

    let ink = if fill.is_some() {
        Color32::from_gray(248)
    } else {
        Color32::from_gray(150)
    };
    let shadow = Color32::from_black_alpha(if fill.is_some() { 110 } else { 60 });
    let drop = Vec2::new(0.0, (size * 0.03).max(1.0));
    let inner = r.shrink(size * 0.24);
    let w = inner.width();
    let c = inner.center();
    // Draws the mark once as its shadow, then in white.
    let mark = |off: Vec2, color: Color32, cut: Color32| {
        let c = c + off;
        let Some(o) = &o else {
            // A person: head and shoulders.
            p.circle_filled(c + Vec2::new(0.0, -w * 0.2), w * 0.23, color);
            let r = (w * 0.4) as u8;
            let body = Rect::from_center_size(c + Vec2::new(0.0, w * 0.36), Vec2::new(w * 0.92, w * 0.42));
            p.rect_filled(body, CornerRadius { nw: r, ne: r, sw: 2, se: 2 }, color);
            return;
        };
        if o.contains("windows") {
            // Four panes in perspective-free flat style; Server = outlined panes.
            let server = o.contains("server");
            let gap = (size * 0.06).max(1.5);
            let h = (w - gap) / 2.0;
            for (dx, dy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let min = inner.min + off + Vec2::new(dx * (h + gap), dy * (h + gap));
                let pane = Rect::from_min_size(min, Vec2::splat(h));
                let pr = CornerRadius::same((size * 0.04) as u8);
                if server {
                    p.rect_stroke(
                        pane,
                        pr,
                        Stroke::new((size * 0.04).max(1.0), color),
                        StrokeKind::Inside,
                    );
                } else {
                    p.rect_filled(pane, pr, color);
                }
            }
        } else if o.contains("ubuntu") {
            // Circle of friends: a ring in three parts, a head at each gap.
            let ring = w * 0.36;
            let stroke = Stroke::new(size * 0.055, color);
            for k in 0..3 {
                let a = k as f32 * std::f32::consts::TAU / 3.0 - std::f32::consts::FRAC_PI_2 + 0.35;
                paint_arc(
                    p,
                    c,
                    ring,
                    a + 0.55,
                    a + std::f32::consts::TAU / 3.0 - 0.55,
                    stroke,
                );
                p.circle_filled(
                    c + Vec2::angled(a) * (ring + size * 0.06),
                    size * 0.065,
                    color,
                );
            }
        } else if o.contains("linux")
            || o.contains("debian")
            || o.contains("fedora")
            || o.contains("mint")
        {
            // A penguin: white body, the tile showing through as belly and eyes.
            let body = Rect::from_center_size(c, Vec2::new(w * 0.74, w * 1.0));
            p.rect_filled(body, CornerRadius::same((w * 0.37) as u8), color);
            for dx in [-0.2, 0.2] {
                p.circle_filled(c + Vec2::new(w * dx, w * 0.46), w * 0.1, color);
            }
            if cut != Color32::TRANSPARENT {
                let belly = Rect::from_center_size(
                    c + Vec2::new(0.0, w * 0.17),
                    Vec2::new(w * 0.44, w * 0.54),
                );
                p.rect_filled(belly, CornerRadius::same((w * 0.22) as u8), cut);
                for dx in [-0.11, 0.11] {
                    p.circle_filled(c + Vec2::new(w * dx, -w * 0.25), w * 0.055, cut);
                }
                let beak = c + Vec2::new(0.0, -w * 0.13);
                p.add(egui::Shape::convex_polygon(
                    vec![
                        beak + Vec2::new(-w * 0.08, -w * 0.03),
                        beak + Vec2::new(w * 0.08, -w * 0.03),
                        beak + Vec2::new(0.0, w * 0.06),
                    ],
                    cut,
                    Stroke::NONE,
                ));
            }
        } else {
            // Any other system: a small monitor on its stand.
            let inner = inner.translate(off);
            let s = Stroke::new(size * 0.065, color);
            let screen = Rect::from_min_max(
                inner.min + Vec2::new(0.0, w * 0.06),
                inner.max - Vec2::new(0.0, w * 0.3),
            );
            p.rect_stroke(screen, CornerRadius::same(2), s, StrokeKind::Inside);
            p.line_segment(
                [
                    Pos2::new(c.x, screen.bottom()),
                    Pos2::new(c.x, inner.bottom() - w * 0.08),
                ],
                s,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - w * 0.22, inner.bottom() - w * 0.06),
                    Pos2::new(c.x + w * 0.22, inner.bottom() - w * 0.06),
                ],
                s,
            );
        }
    };
    mark(drop, shadow, Color32::TRANSPARENT);
    // Cut-outs take the tile's own colour at the middle of the gradient.
    mark(Vec2::ZERO, ink, base.lerp_to_gamma(Color32::BLACK, 0.12));
}

/// The computer list's order: by name, or (`by_activity`) the busiest
/// computers first, then the other online ones, then the rest, each by name.
fn sort_machines(listed: &mut [&MachineView], by_activity: bool) {
    listed.sort_by_cached_key(|m| m.machine.name.to_lowercase());
    if by_activity {
        let score = |m: &MachineView| {
            m.activity
                .filter(|_| m.online)
                .map_or(if m.online { -0.5 } else { -1.0 }, |a| a.score())
        };
        listed.sort_by(|a, b| score(b).total_cmp(&score(a)));
    }
}

/// The colour behind a computer's system icon: its activity while online
/// (black = nobody at it, red = very busy), else none.
fn activity_fill(m: &MachineView) -> Option<Color32> {
    let [r, g, b] = m.activity.filter(|_| m.online)?.rgb();
    Some(Color32::from_rgb(r, g, b))
}

/// Whether a computer in the list matches the (lower-case) search text:
/// name, host name, OS, notes and, while it is online, its IP addresses.
fn matches_search(m: &MachineView, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    let mi = &m.machine;
    let addrs = m
        .stats
        .as_ref()
        .filter(|_| m.online)
        .map(|s| s.addrs().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    format!("{} {} {} {} {addrs}", mi.name, mi.hostname, mi.os, mi.notes)
        .to_lowercase()
        .contains(q)
}

/// The addresses shown next to a computer's name in the list: its IPv4
/// ones, or the first IPv6 one when it has no IPv4 address.
fn list_addrs(s: &crate::sysstat::SystemStats) -> String {
    let v4: Vec<&str> = s.addrs().filter(|a| !a.contains(':')).collect();
    if v4.is_empty() {
        s.addrs().next().unwrap_or_default().to_string()
    } else {
        v4.join(", ")
    }
}

/// Highlight deadlines of located computers after a refresh (`ago` from the
/// server, counted from `now`); returns the ids that were not highlighted yet.
fn update_located(until: &mut HashMap<String, Instant>, o: &Overview, now: Instant) -> Vec<String> {
    until.retain(|_, t| *t > now);
    let mut new = Vec::new();
    for m in &o.machines {
        let Some(ago) = m.located else { continue };
        let left = crate::proto::LOCATE_SHOWN_SECS.saturating_sub(ago);
        if left == 0 {
            continue;
        }
        if until
            .insert(m.machine.id.clone(), now + Duration::from_secs(left))
            .is_none()
        {
            new.push(m.machine.id.clone());
        }
    }
    new
}

/// What the left panel lists for administrators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListTab {
    Computers,
    Users,
    Settings,
}

/// A user waiting for an administrator to let them in.
fn is_asking(u: &UserView) -> bool {
    u.role == "user" && u.access_asked > 0
}

/// The Users tab's people (role User): asking ones first, then by name.
fn people_in_order(users: &[UserView]) -> Vec<UserView> {
    let mut v: Vec<UserView> = users.iter().filter(|u| u.role == "user").cloned().collect();
    v.sort_by_key(|u| (!is_asking(u), u.access_asked, u.name.to_lowercase()));
    v
}

/// A user's access in words, with its colour.
fn access_line(u: &UserView, now: u64) -> (String, Color32) {
    if now < u.access_until {
        (
            format!(
                "Can use their computers until {} · {} left",
                clock_at(u.access_until),
                time_left(u.access_until - now)
            ),
            OK,
        )
    } else if u.access_asked > 0 {
        (format!("Asking for access since {}", clock_at(u.access_asked)), AMBER)
    } else {
        ("No access now".into(), MUTED)
    }
}

/// The computers given to `u`, in the overview's order.
fn user_machines<'a>(ov: &'a Overview, u: &UserView) -> Vec<&'a MachineView> {
    ov.machines.iter().filter(|m| u.machines.contains(&m.machine.id)).collect()
}

/// A user's state as the dot beside their name: colour and words.
fn user_state(u: &UserView, now: u64) -> (Color32, &'static str) {
    if now < u.access_until {
        (OK, "Has access now")
    } else if is_asking(u) {
        (AMBER, "Asking for access")
    } else {
        (Color32::from_rgb(89, 97, 109), "No access now")
    }
}

/// The colour of a user's icon tile: green with access, amber while asking,
/// neutral otherwise.
fn user_fill(u: &UserView, now: u64) -> Option<Color32> {
    if now < u.access_until {
        Some(Color32::from_rgb(30, 110, 72))
    } else if is_asking(u) {
        Some(Color32::from_rgb(150, 100, 20))
    } else {
        None
    }
}

/// Where Claude Desktop is downloaded.
const CLAUDE_DOWNLOAD: &str = "https://claude.ai/download";

/// The open section in the Settings tab, drawn like a picked `user_row`.
fn settings_row(ui: &mut egui::Ui, name: &str, about: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 54.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), Color32::from_rgb(31, 50, 52));
    let bar = Rect::from_min_size(rect.min + Vec2::new(0.0, 10.0), Vec2::new(3.0, rect.height() - 20.0));
    p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    let x = rect.min.x + 14.0;
    let width = rect.max.x - 10.0 - x;
    one_line(p, Pos2::new(x, rect.min.y + 18.0), name, 14.5, TEXT, width);
    one_line(p, Pos2::new(x, rect.min.y + 37.0), about, 12.0, MUTED, width);
}

/// One user in the Users tab, drawn like `machine_row`: icon, name + sign-in,
/// their computers below, the access as a pill and the state dot on the right.
fn user_row(ui: &mut egui::Ui, u: &UserView, computers: &[&str], selected: bool, now: u64) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 54.0), Sense::click());
    let p = ui.painter();
    let fill = if selected {
        Color32::from_rgb(31, 50, 52)
    } else if resp.hovered() {
        PANEL2
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if selected {
        let bar = Rect::from_min_size(rect.min + Vec2::new(0.0, 10.0), Vec2::new(3.0, rect.height() - 20.0));
        p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    }
    let icon = Rect::from_min_size(rect.min + Vec2::new(10.0, 11.0), Vec2::splat(32.0));
    paint_user_glyph(p, icon, user_fill(u, now));
    let x = rect.min.x + 52.0;
    // Name and sign-in as two texts (the name stays findable on its own).
    let name = p.layout_no_wrap(u.name.clone(), FontId::proportional(14.5), TEXT);
    let name_w = name.size().x;
    p.galley(Pos2::new(x, rect.min.y + 18.0 - name.size().y / 2.0), name, TEXT);
    let login_x = x + name_w + 8.0;
    one_line(p, Pos2::new(login_x, rect.min.y + 18.5), &u.login, 12.0, MUTED, rect.max.x - 40.0 - login_x);
    // The access as a pill at the right of the second line.
    let mut sub_right = rect.max.x - 10.0;
    let pill = if now < u.access_until {
        Some((format!("until {} · {} left", clock_at(u.access_until), time_left(u.access_until - now)), OK))
    } else if is_asking(u) {
        Some((format!("asking since {}", clock_at(u.access_asked)), AMBER))
    } else {
        None
    };
    if let Some((text, color)) = pill {
        let galley = p.layout_no_wrap(text, FontId::proportional(11.5), color);
        let size = galley.size() + Vec2::new(14.0, 4.0);
        let r = Rect::from_min_size(Pos2::new(rect.max.x - 24.0 - size.x, rect.min.y + 37.0 - size.y / 2.0), size);
        p.rect_filled(r, CornerRadius::same(255), color.gamma_multiply(0.16));
        p.rect_stroke(r, CornerRadius::same(255), Stroke::new(1.0, color.gamma_multiply(0.6)), egui::StrokeKind::Inside);
        p.galley(r.center() - galley.size() / 2.0, galley, color);
        sub_right = r.min.x - 8.0;
    }
    let sub = if computers.is_empty() { "no computers yet".to_string() } else { computers.join(", ") };
    one_line(p, Pos2::new(x, rect.min.y + 37.0), &sub, 12.0, MUTED, sub_right - x);
    let (dot, state) = user_state(u, now);
    p.circle_filled(Pos2::new(rect.max.x - 14.0, rect.min.y + 27.0), 4.5, dot);
    let (line, _) = access_line(u, now);
    resp.on_hover_text(format!("{state}\n{line}")).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// "18:30" on this computer's clock.
fn clock_at(unix: u64) -> String {
    let local = unix as i64 + crate::activity::local_offset_minutes() as i64 * 60;
    let day = local.rem_euclid(86_400);
    format!("{:02}:{:02}", day / 3600, day / 60 % 60)
}

/// "3 h 20 min", "45 min" (rounded up to the minute).
fn time_left(secs: u64) -> String {
    let mins = secs.div_ceil(60);
    match (mins / 60, mins % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// "03:12" = 3 hours 12 minutes.
fn hh_mm(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 3600, secs / 60 % 60)
}

fn machine_row(
    ui: &mut egui::Ui,
    m: &MachineView,
    tags: &[&Tag],
    connected: &[SessionView],
    selected: bool,
    in_session: bool,
    located: bool,
    now: u64,
) -> egui::Response {
    let stats = m.stats.as_ref().filter(|_| m.online);
    let notes = m
        .machine
        .notes
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty());
    let who = stats.and_then(crate::sysstat::user_line);
    let extra = stats.map_or(0, |s| 1 + usize::from(!s.disks.is_empty()))
        + usize::from(notes.is_some())
        + usize::from(who.is_some());
    let tag_line = if tags.is_empty() { 0.0 } else { 21.0 };
    let height = 54.0 + 17.0 * extra as f32 + tag_line;
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let p = ui.painter();
    let fill = if selected {
        Color32::from_rgb(31, 50, 52)
    } else if resp.hovered() {
        PANEL2
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(8), fill);
    if m.added.is_some() && !selected {
        p.rect_filled(rect, CornerRadius::same(8), NEW_PC.gamma_multiply(0.07));
        let bar = Rect::from_min_size(
            rect.min + Vec2::new(0.0, 10.0),
            Vec2::new(3.0, rect.height() - 20.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), NEW_PC);
    }
    if located {
        // Breathes slowly, so it is seen without blinking.
        let t = ui.input(|i| i.time) as f32;
        let glow = 0.5 + 0.5 * (t * std::f32::consts::TAU / 1.6).sin();
        p.rect_filled(
            rect,
            CornerRadius::same(8),
            LOCATE.gamma_multiply(0.10 + 0.12 * glow),
        );
        p.rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(8),
            Stroke::new(1.5 + glow, LOCATE),
            egui::StrokeKind::Inside,
        );
    }
    if selected {
        let bar = Rect::from_min_size(
            rect.min + Vec2::new(0.0, 10.0),
            Vec2::new(3.0, rect.height() - 20.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    }
    let icon = Rect::from_min_size(rect.min + Vec2::new(10.0, 11.0), Vec2::splat(32.0));
    paint_os_glyph(p, icon, &m.machine.os, activity_fill(m));
    let name_color = if m.online { TEXT } else { MUTED };
    let text_w = rect.width() - 52.0 - 40.0;
    let x = rect.min.x + 52.0;
    let mut name = egui::text::LayoutJob::simple_singleline(
        m.machine.name.clone(),
        FontId::proportional(14.5),
        name_color,
    );
    if let Some(addrs) = stats.map(list_addrs).filter(|a| !a.is_empty()) {
        name.append(
            &format!("   {addrs}"),
            0.0,
            egui::TextFormat::simple(FontId::proportional(12.0), MUTED),
        );
    }
    paint_job(p, Pos2::new(x, rect.min.y + 18.0), name, text_w);
    let owner = if m.user_names.is_empty() {
        String::new()
    } else {
        format!("{} · ", m.user_names.join(", "))
    };
    let sub = if m.online {
        format!("{owner}{}", m.machine.os)
    } else {
        let state = if m.waking {
            "waking up"
        } else if m.asleep {
            "asleep"
        } else {
            "offline"
        };
        format!(
            "{state} · {} ago · {}",
            human_duration(now.saturating_sub(m.machine.last_seen)),
            m.machine.os
        )
    };
    // Pills at the right of the second line (the row keeps its height):
    // "new · 03:12 ago" and "controlled" / "MCP · watched"...
    let mut sub_right = rect.max.x - 24.0;
    let mut pills = 0;
    let mut pill = |text: String, color: Color32| {
        pills += 1;
        let galley = p.layout_no_wrap(text, FontId::proportional(11.5), color);
        let size = galley.size() + Vec2::new(14.0, 4.0);
        let r = Rect::from_min_size(
            Pos2::new(sub_right - size.x, rect.min.y + 37.0 - size.y / 2.0),
            size,
        );
        p.rect_filled(r, CornerRadius::same(255), color.gamma_multiply(0.16));
        p.rect_stroke(
            r,
            CornerRadius::same(255),
            Stroke::new(1.0, color.gamma_multiply(0.6)),
            egui::StrokeKind::Inside,
        );
        p.galley(r.center() - galley.size() / 2.0, galley, color);
        sub_right = r.min.x - 8.0;
    };
    if let Some(ago) = m.added {
        // Found at a glance in a long list.
        pill(format!("new · {} ago", hh_mm(ago)), NEW_PC);
    }
    if let Some((text, color)) = in_use_pill(connected) {
        pill(text, color);
    }
    if pills == 0 {
        sub_right = rect.max.x - 10.0;
    }
    one_line(
        p,
        Pos2::new(x, rect.min.y + 37.0),
        &sub,
        12.0,
        MUTED,
        sub_right - x,
    );
    let mut y = rect.min.y + 54.0;
    if !tags.is_empty() {
        paint_tags(p, Pos2::new(x, y - 2.0), tags, rect.max.x - x - 10.0);
        y += tag_line;
    }
    if let Some(w) = &who {
        one_line(p, Pos2::new(x, y), w, 12.0, MUTED, rect.max.x - x - 10.0);
        y += 17.0;
    }
    if let Some(s) = stats {
        let mut job = egui::text::LayoutJob::default();
        let font = FontId::proportional(12.0);
        let mut part = |text: String, color: Color32| {
            job.append(&text, 0.0, egui::TextFormat::simple(font.clone(), color));
        };
        let mut cpu_x = x;
        if let Some(u) = m.ups.as_ref().and_then(|r| r.main()) {
            // The UPS battery: colour = its health, filled = its charge.
            let icon = Rect::from_center_size(Pos2::new(x + 8.0, y), Vec2::new(15.0, 9.0));
            paint_battery(ui, icon, u);
            cpu_x += 23.0;
        }
        part(format!("CPU {:.0}%", s.cpu), load_color(s.cpu));
        part("  ·  ".into(), MUTED);
        let mem = if s.mem_total > 0 {
            s.mem_used as f32 * 100.0 / s.mem_total as f32
        } else {
            0.0
        };
        part(
            format!(
                "RAM {} of {}",
                crate::sysstat::human_bytes(s.mem_used),
                crate::sysstat::human_bytes(s.mem_total)
            ),
            load_color(mem),
        );
        paint_job(p, Pos2::new(cpu_x, y), job, rect.max.x - cpu_x - 10.0);
        y += 17.0;
        if !s.disks.is_empty() {
            let mut job = egui::text::LayoutJob::default();
            for (i, d) in s.disks.iter().enumerate() {
                if i > 0 {
                    job.append("  ·  ", 0.0, egui::TextFormat::simple(font.clone(), MUTED));
                }
                let used = 100.0 - d.free as f32 * 100.0 / d.total.max(1) as f32;
                let text = format!("{} {} free", d.name, crate::sysstat::human_bytes(d.free));
                job.append(
                    &text,
                    0.0,
                    egui::TextFormat::simple(font.clone(), load_color(used)),
                );
            }
            paint_job(p, Pos2::new(x, y), job, rect.max.x - x - 10.0);
            y += 17.0;
        }
    }
    if let Some(n) = notes {
        let job = egui::text::LayoutJob::single_section(
            n.to_string(),
            egui::TextFormat {
                font_id: FontId::proportional(12.0),
                color: AMBER.linear_multiply(0.85),
                italics: true,
                ..Default::default()
            },
        );
        paint_job(p, Pos2::new(x, y), job, rect.max.x - x - 10.0);
    }
    let dot = if in_session {
        ACCENT
    } else if m.online {
        OK
    } else {
        Color32::from_rgb(89, 97, 109)
    };
    let mid = rect.min.y + 27.0;
    p.circle_filled(Pos2::new(rect.max.x - 14.0, mid), 4.5, dot);
    if !m.up_to_date {
        // Small "arrow up": this helper is older than the published version.
        let c = Pos2::new(rect.max.x - 30.0, mid);
        let color = if m.update_error.is_some() {
            DANGER
        } else {
            AMBER
        };
        let tri = vec![
            c + Vec2::new(0.0, -5.0),
            c + Vec2::new(5.0, 2.0),
            c + Vec2::new(-5.0, 2.0),
        ];
        p.add(egui::Shape::convex_polygon(tri, color, Stroke::NONE));
        p.rect_filled(
            Rect::from_center_size(c + Vec2::new(0.0, 4.0), Vec2::new(3.0, 4.0)),
            CornerRadius::ZERO,
            color,
        );
    }
    let health = m
        .disk_health
        .as_ref()
        .filter(|r| r.level >= crate::disk_health::Level::Watch);
    if let Some(r) = health {
        // A small disk: one of its disks needs a look (details card says why).
        let right = if m.up_to_date { 30.0 } else { 46.0 };
        let c = Pos2::new(rect.max.x - right, mid);
        let color = disk_level_color(r.level);
        p.rect_stroke(
            Rect::from_center_size(c, Vec2::new(12.0, 10.0)),
            CornerRadius::same(2),
            Stroke::new(1.5, color),
            egui::StrokeKind::Inside,
        );
        p.circle_filled(c + Vec2::new(2.5, 1.5), 1.6, color);
    }
    let mut hover: Vec<String> = Vec::new();
    if !connected.is_empty() {
        let lines: Vec<String> = connected.iter().map(|s| session_line(s, now)).collect();
        hover.push(format!("Connected now\n{}", lines.join("\n")));
    }
    hover.extend(stats.filter(|s| !s.disks.is_empty()).map(disk_details));
    if let Some(r) = &m.ups {
        hover.push(format!("UPS\n{}", r.summary().join("\n")));
    }
    if let Some(r) = health {
        hover.push(format!(
            "Disk health: {}\n{}",
            r.level.label(),
            r.problems().join("\n")
        ));
    }
    let resp = if hover.is_empty() {
        resp
    } else {
        resp.on_hover_text(hover.join("\n\n"))
    };
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn disk_level_color(l: crate::disk_health::Level) -> Color32 {
    use crate::disk_health::Level;
    match l {
        Level::Replace => DANGER,
        Level::Watch => AMBER,
        Level::Ok => OK,
        Level::Unknown => MUTED,
    }
}

/// A battery icon in `r`: outline in the UPS's health colour, filled as far
/// as it is charged; it pulses while the computer runs on it.
fn paint_battery(ui: &egui::Ui, r: Rect, u: &crate::ups::UpsView) {
    let p = ui.painter();
    let mut color = disk_level_color(u.shown_level());
    if u.ups.on_battery {
        let t = ui.input(|i| i.time) as f32;
        color = color.gamma_multiply(0.55 + 0.45 * (t * std::f32::consts::TAU / 1.4).sin().abs());
        animate(ui.ctx(), Duration::from_millis(60));
    }
    let body = Rect::from_min_max(r.min, Pos2::new(r.max.x - 2.0, r.max.y));
    p.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.3, color),
        egui::StrokeKind::Inside,
    );
    p.rect_filled(
        Rect::from_center_size(
            Pos2::new(r.max.x - 1.0, r.center().y),
            Vec2::new(2.0, r.height() * 0.45),
        ),
        CornerRadius::ZERO,
        color,
    );
    let charge = battery_fill(&u.ups);
    let inner = body.shrink(2.4);
    if charge > 0.0 {
        let fill = Rect::from_min_size(
            inner.min,
            Vec2::new(inner.width() * charge.max(0.12), inner.height()),
        );
        p.rect_filled(fill, CornerRadius::same(1), color);
    }
}

/// How far the battery icon is filled: its charge; full when the UPS doesn't
/// say, empty (outline only) when it isn't answering.
fn battery_fill(u: &crate::ups::Ups) -> f32 {
    if u.no_answer {
        return 0.0;
    }
    u.charge.map_or(1.0, |c| c as f32 / 100.0).clamp(0.0, 1.0)
}

/// The UPS card's self-test button: sending, and what became of it.
struct UpsTestButton {
    busy: bool,
    /// (text, started fine) of the last click, for a while.
    note: Option<(String, bool)>,
}

/// Self-test result in words and colour.
fn test_text(t: Option<crate::ups::TestResult>) -> (&'static str, Color32) {
    use crate::ups::TestResult;
    match t {
        Some(TestResult::Passed) => ("passed", OK),
        Some(TestResult::Warning) => ("passed with a warning", AMBER),
        Some(TestResult::Error) => ("FAILED", DANGER),
        Some(TestResult::InProgress) => ("running now…", ACCENT),
        Some(t) => (t.label(), MUTED),
        None => ("not reported by this UPS", MUTED),
    }
}

/// Every UPS connected to the computer: battery health, charge, power cuts,
/// and "Run self-test" with its result beside it. `true` = the button was
/// clicked.
fn ups_card(
    ui: &mut egui::Ui,
    r: &crate::ups::UpsReport,
    online: bool,
    now: u64,
    test: &UpsTestButton,
) -> bool {
    use crate::disk_health::Level;
    use crate::ups::minutes_text;
    let mut clicked = false;
    card(ui, f32::INFINITY, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("UPS").size(16.0).strong());
            let when = if online {
                "read every 15 s".to_string()
            } else {
                format!(
                    "last read {} ago",
                    human_duration(now.saturating_sub(r.checked))
                )
            };
            ui.label(RichText::new(when).color(MUTED));
        });
        match r.level {
            Level::Replace => {
                ui.label(RichText::new("Replace the battery marked red now: it may not carry the computer through a power cut.").color(DANGER));
            }
            Level::Watch => {
                ui.label(
                    RichText::new(
                        "Keep an eye on the battery marked yellow and plan to replace it.",
                    )
                    .color(AMBER),
                );
            }
            _ => {}
        }
        for u in &r.units {
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            let x = &u.ups;
            ui.horizontal(|ui| {
                let (icon, _) = ui.allocate_exact_size(Vec2::new(20.0, 12.0), Sense::hover());
                paint_battery(ui, icon.shrink2(Vec2::new(1.0, 1.0)), u);
                ui.label(RichText::new(x.name()).strong());
                let mut about = Vec::new();
                if let Some(w) = x.watts {
                    about.push(format!("{w} W"));
                }
                if !x.serial.is_empty() {
                    about.push(format!("serial {}", x.serial));
                }
                ui.label(RichText::new(about.join(" · ")).color(MUTED));
            });
            let indent = |ui: &mut egui::Ui, text: RichText| {
                ui.horizontal(|ui| {
                    ui.add_space(26.0);
                    ui.label(text);
                });
            };
            if x.on_battery {
                let since = u
                    .on_battery_since
                    .map(|t| format!(" for {}", human_duration(now.saturating_sub(t))))
                    .unwrap_or_default();
                indent(
                    ui,
                    RichText::new(format!(
                        "No mains power: running on battery{since} · {}",
                        x.charge_text()
                    ))
                    .color(AMBER)
                    .strong(),
                );
            }
            let mut facts = vec![u.verdict().to_string()];
            if !x.on_battery {
                if let Some(c) = x.charge {
                    facts.push(format!(
                        "charged {c}%{}",
                        if x.charging { " (charging)" } else { "" }
                    ));
                }
                if let Some(rt) = x.runtime {
                    facts.push(format!("lasts about {}", minutes_text(rt)));
                }
            }
            if let Some(l) = x.load {
                facts.push(format!("load {l}%"));
            }
            if let Some(v) = x.input_volts.filter(|_| !x.on_battery) {
                facts.push(format!("mains {v:.0} V"));
            }
            if let Some(t) = x.temp {
                facts.push(format!("{t:.0} °C"));
            }
            indent(ui, RichText::new(facts.join(" · ")).color(MUTED));
            let mut more = Vec::new();
            if let Some((cur, then, share)) = u.runtime_trend {
                more.push(if share < 0.95 {
                    format!(
                        "runtime at full charge was {}, now {} ({:.0}%)",
                        minutes_text(then),
                        minutes_text(cur),
                        share * 100.0
                    )
                } else {
                    format!("runtime at full charge steady ({})", minutes_text(cur))
                });
            }
            more.push(format!(
                "first seen {} ago",
                human_duration(now.saturating_sub(u.first_seen))
            ));
            indent(ui, RichText::new(more.join(" · ")).color(MUTED));
            // The self-test: button, then its result right beside it.
            ui.horizontal(|ui| {
                ui.add_space(26.0);
                let why_not = if !online {
                    Some("The computer is offline".to_string())
                } else {
                    crate::ups::may_start_test(std::slice::from_ref(x)).err()
                };
                let b = egui::Button::new("Run self-test...");
                let resp = ui.add_enabled(why_not.is_none() && !test.busy, b);
                let resp = match &why_not {
                    Some(w) => resp.on_disabled_hover_text(format!("Not now: {w}")),
                    None => resp.on_hover_text("The UPS runs the computer on its battery for about 10 s and checks it (asks first)"),
                };
                if resp.clicked() {
                    clicked = true;
                }
                if test.busy || x.test == Some(crate::ups::TestResult::InProgress) {
                    spinner(ui);
                }
                let (word, color) = test_text(x.test);
                ui.label(RichText::new("Self-test:").color(MUTED));
                ui.label(RichText::new(word).color(color).strong());
                if let Some(at) = u.test_at.filter(|_| x.test != Some(crate::ups::TestResult::InProgress)) {
                    ui.label(RichText::new(format!("{} ago", human_duration(now.saturating_sub(at)))).color(MUTED));
                }
            });
            if let Some((text, ok)) = &test.note {
                indent(
                    ui,
                    RichText::new(text).color(if *ok { MUTED } else { DANGER }),
                );
            }
            let cuts = &u.outages;
            if !cuts.is_empty() {
                let last = cuts[0];
                let lowest = last
                    .lowest
                    .map(|l| format!(", down to {l}%"))
                    .unwrap_or_default();
                indent(
                    ui,
                    RichText::new(format!(
                        "{} power cut{} in {} days · last {} ago, {} on battery{lowest}",
                        cuts.len(),
                        if cuts.len() == 1 { "" } else { "s" },
                        crate::ups::OUTAGE_DAYS,
                        human_duration(now.saturating_sub(last.start)),
                        minutes_text(last.secs as u32),
                    ))
                    .color(MUTED),
                );
            }
            for why in &u.reasons {
                indent(
                    ui,
                    RichText::new(why).color(match u.level {
                        Level::Unknown | Level::Ok => MUTED,
                        l => disk_level_color(l),
                    }),
                );
            }
            if let Some(w) = &u.warning {
                indent(ui, RichText::new(w).color(AMBER).strong());
            }
        }
    });
    clicked
}

/// Every physical disk with its health, from the helper's last check (also
/// while the computer is offline).
fn disk_health_card(ui: &mut egui::Ui, r: &crate::disk_health::DiskReport, now: u64) {
    use crate::disk_health::Level;
    card(ui, f32::INFINITY, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Disk health").size(16.0).strong());
            let ago = human_duration(now.saturating_sub(r.checked));
            ui.label(RichText::new(format!("checked {ago} ago · every 6 h")).color(MUTED));
        });
        match r.level {
            Level::Replace => {
                ui.label(RichText::new("Replace the disk marked red soon, and make sure its data is backed up now.").color(DANGER));
            }
            Level::Watch => {
                ui.label(
                    RichText::new("Keep an eye on the disk marked yellow and plan to replace it.")
                        .color(AMBER),
                );
            }
            _ => {}
        }
        if r.disks.is_empty() {
            ui.label(RichText::new("Windows listed no disks.").color(MUTED));
        }
        for d in &r.disks {
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            let disk = &d.disk;
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot.center(), 5.0, disk_level_color(d.level));
                ui.label(RichText::new(&disk.model).strong());
                let mut about = vec![disk.kind()];
                if disk.size > 0 {
                    about.push(crate::disk_health::size_text(disk.size));
                }
                if !disk.volumes.is_empty() {
                    about.push(disk.volumes.join(" "));
                }
                ui.label(RichText::new(about.join(" · ")).color(MUTED));
            });
            let mut facts = vec![d.level.label().to_string()];
            if let Some(w) = disk.wear {
                facts.push(format!("{w}% of rated life used"));
            }
            if let Some(t) = disk.temp {
                facts.push(format!("{t} °C"));
            }
            if let Some(h) = disk.hours {
                facts.push(format!("{} h in use ({:.1} years)", h, h as f64 / 8766.0));
            }
            if let Some(e) = disk.errors() {
                facts.push(format!("{e} uncorrected errors"));
            }
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label(RichText::new(facts.join(" · ")).color(MUTED));
            });
            for why in &d.reasons {
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    ui.label(RichText::new(why).color(match d.level {
                        Level::Unknown | Level::Ok => MUTED,
                        l => disk_level_color(l),
                    }));
                });
            }
        }
    });
}

/// CPU, memory and every disk of an online computer.
fn stats_card(
    ui: &mut egui::Ui,
    s: &crate::sysstat::SystemStats,
    load: &[crate::sysstat::LoadPoint],
) {
    use crate::sysstat::human_bytes;
    card(ui, f32::INFINITY, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("System").size(16.0).strong());
            ui.label(RichText::new("updated every 30 s").color(MUTED));
        });
        ui.add_space(6.0);
        if s.user.is_some() || s.joined.is_some() {
            egui::Grid::new("who")
                .num_columns(2)
                .spacing(Vec2::new(14.0, 6.0))
                .show(ui, |ui| {
                    ui.label("Signed in");
                    ui.label(RichText::new(s.user.as_deref().unwrap_or("nobody")).color(MUTED));
                    ui.end_row();
                    if let Some(j) = &s.joined {
                        let (kind, name) = match j {
                            crate::sysstat::Joined::Workgroup(n) => ("Workgroup", n),
                            crate::sysstat::Joined::Domain(n) => ("Domain", n),
                        };
                        ui.label(kind);
                        ui.label(RichText::new(name).color(MUTED));
                        ui.end_row();
                    }
                });
            ui.add_space(6.0);
        }
        if !s.ifaces.is_empty() {
            egui::Grid::new("ifaces")
                .num_columns(2)
                .spacing(Vec2::new(14.0, 6.0))
                .show(ui, |ui| {
                    for i in &s.ifaces {
                        ui.label(&i.name);
                        ui.label(RichText::new(i.addrs.join(", ")).color(MUTED));
                        ui.end_row();
                    }
                });
            ui.add_space(6.0);
        }
        let mem = s.mem_used as f32 * 100.0 / s.mem_total.max(1) as f32;
        let mut rows = vec![
            (
                format!("CPU · {} cores", s.cores),
                s.cpu,
                format!("{:.0}% busy", s.cpu),
            ),
            (
                "Memory".to_string(),
                mem,
                format!(
                    "{} of {} used",
                    human_bytes(s.mem_used),
                    human_bytes(s.mem_total)
                ),
            ),
        ];
        for d in &s.disks {
            let used = 100.0 - d.free as f32 * 100.0 / d.total.max(1) as f32;
            rows.push((
                format!("Disk {}", d.name),
                used,
                format!("{} free of {}", human_bytes(d.free), human_bytes(d.total)),
            ));
        }
        egui::Grid::new("stats")
            .num_columns(3)
            .spacing(Vec2::new(14.0, 6.0))
            .show(ui, |ui| {
                for (name, pct, text) in rows {
                    ui.label(name);
                    let color = match load_color(pct) {
                        MUTED => ACCENT,
                        c => c,
                    };
                    ui.add(
                        egui::ProgressBar::new(pct / 100.0)
                            .desired_width(220.0)
                            .desired_height(8.0)
                            .fill(color),
                    );
                    ui.label(RichText::new(text).color(MUTED));
                    ui.end_row();
                }
            });
        if !load.is_empty() {
            ui.add_space(12.0);
            let series = [
                Series {
                    name: "CPU",
                    color: ACCENT,
                    fill: true,
                    values: load.iter().map(|l| Some(l.cpu)).collect(),
                },
                Series {
                    name: "Memory",
                    color: MEM_LINE,
                    fill: false,
                    values: load.iter().map(|l| Some(l.mem)).collect(),
                },
            ];
            line_chart(
                ui,
                "CPU and memory · last 10 minutes",
                load,
                &series,
                100.0,
                |v| format!("{v:.0}%"),
                false,
            );
        }
        if load.iter().any(|l| l.net.is_some()) {
            ui.add_space(12.0);
            let series = [
                Series {
                    name: "In",
                    color: ACCENT,
                    fill: true,
                    values: load.iter().map(|l| l.net.map(|n| n.rx as f32)).collect(),
                },
                Series {
                    name: "Out",
                    color: OUT_LINE,
                    fill: false,
                    values: load.iter().map(|l| l.net.map(|n| n.tx as f32)).collect(),
                },
            ];
            let top = series
                .iter()
                .flat_map(|s| s.values.iter().flatten())
                .fold(0.0f32, |a, &b| a.max(b));
            line_chart(
                ui,
                "Network · last 10 minutes",
                load,
                &series,
                rate_axis_max(top),
                |v| crate::sysstat::human_rate(v as f64),
                true,
            );
        }
    });
}

/// Colour of the memory line (CPU uses `ACCENT`).
const MEM_LINE: Color32 = Color32::from_rgb(122, 162, 247);
/// Colour of the "sent" network line (received uses `ACCENT`).
const OUT_LINE: Color32 = Color32::from_rgb(187, 134, 252);
/// Two heartbeats are normally 30 s apart; a longer pause (helper restarted)
/// breaks the lines.
const CHART_GAP: u64 = 75;

/// One line of a [`line_chart`]: a value per load point (`None`: not known then).
struct Series<'a> {
    name: &'a str,
    color: Color32,
    /// Soft fill under the line.
    fill: bool,
    values: Vec<Option<f32>>,
}

/// The connected pieces of one line: no point missing and no pause longer
/// than [`CHART_GAP`] inside a piece.
fn chart_runs(times: &[u64], values: &[Option<f32>]) -> Vec<Vec<(u64, f32)>> {
    let mut runs: Vec<Vec<(u64, f32)>> = Vec::new();
    let mut last: Option<u64> = None;
    for (&t, v) in times.iter().zip(values) {
        match v {
            Some(v) => {
                if last.is_none_or(|l| t.saturating_sub(l) > CHART_GAP) {
                    runs.push(Vec::new());
                }
                runs.last_mut().unwrap().push((t, *v));
                last = Some(t);
            }
            None => last = None,
        }
    }
    runs
}

/// Top of the network chart: the busiest moment rounded up to 1, 2 or 5 of
/// a byte unit (so the axis reads "5 MB/s", "200 KB/s"), at least 10 KB/s
/// so a quiet computer does not look busy.
fn rate_axis_max(top: f32) -> f32 {
    let top = top.max(10.0 * 1024.0);
    let mut unit = 1.0f32;
    while top / unit >= 1000.0 {
        unit *= 1024.0;
    }
    let v = top / unit;
    let step = 10f32.powf(v.log10().floor());
    let nice = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * step)
        .find(|&n| n >= v * 0.999)
        .unwrap_or(10.0 * step);
    nice * unit
}

/// Lines over the last 10 minutes from 0 to `max` ("now" = the newest point
/// at the right); `legend_values` puts the newest value next to each name.
/// Hovering shows the values of the nearest heartbeat.
fn line_chart(
    ui: &mut egui::Ui,
    title: &str,
    load: &[crate::sysstat::LoadPoint],
    series: &[Series],
    max: f32,
    fmt: impl Fn(f32) -> String,
    legend_values: bool,
) {
    let window = crate::sysstat::LOAD_WINDOW as f32;
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).strong());
        ui.add_space(10.0);
        for s in series {
            let (r, _) = ui.allocate_exact_size(Vec2::new(14.0, 10.0), Sense::hover());
            ui.painter().line_segment(
                [r.left_center(), r.right_center()],
                Stroke::new(2.5, s.color),
            );
            let newest = s.values.last().copied().flatten().filter(|_| legend_values);
            let text = match newest {
                Some(v) => format!("{} {}", s.name, fmt(v)),
                None => s.name.to_string(),
            };
            ui.label(RichText::new(text).color(MUTED));
            ui.add_space(6.0);
        }
    });
    ui.add_space(4.0);
    let axis_w = 64.0;
    let width = ui.available_width().min(760.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 130.0), Sense::hover());
    let p = ui.painter_at(rect.expand(2.0));
    let plot = Rect::from_min_max(
        Pos2::new(rect.min.x + axis_w, rect.min.y + 6.0),
        Pos2::new(rect.max.x - 4.0, rect.max.y - 18.0),
    );
    let small = FontId::proportional(11.0);
    for share in [0.0, 0.5, 1.0] {
        let y = plot.bottom() - plot.height() * share;
        p.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, LINE),
        );
        p.text(
            Pos2::new(plot.left() - 6.0, y),
            Align2::RIGHT_CENTER,
            fmt(max * share),
            small.clone(),
            MUTED,
        );
    }
    for (label, at, align) in [
        ("10 min ago", 0.0, Align2::LEFT_TOP),
        ("5 min ago", 0.5, Align2::CENTER_TOP),
        ("now", 1.0, Align2::RIGHT_TOP),
    ] {
        p.text(
            Pos2::new(plot.left() + plot.width() * at, plot.bottom() + 4.0),
            align,
            label,
            small.clone(),
            MUTED,
        );
    }
    let now = load.last().map(|l| l.t).unwrap_or_default();
    let x = |t: u64| plot.right() - plot.width() * (now.saturating_sub(t) as f32 / window).min(1.0);
    let y =
        |v: f32| plot.bottom() - plot.height() * (v / max.max(f32::MIN_POSITIVE)).clamp(0.0, 1.0);
    let times: Vec<u64> = load.iter().map(|l| l.t).collect();
    // Fills first, so no line is hidden under another series' fill.
    let runs: Vec<Vec<Vec<Pos2>>> = series
        .iter()
        .map(|s| {
            chart_runs(&times, &s.values)
                .into_iter()
                .map(|r| r.into_iter().map(|(t, v)| Pos2::new(x(t), y(v))).collect())
                .collect()
        })
        .collect();
    for (s, pieces) in series.iter().zip(&runs) {
        if !s.fill {
            continue;
        }
        let fill = s.color.gamma_multiply(0.12);
        for w in pieces.iter().flat_map(|pts| pts.windows(2)) {
            let quad = vec![
                w[0],
                w[1],
                Pos2::new(w[1].x, plot.bottom()),
                Pos2::new(w[0].x, plot.bottom()),
            ];
            p.add(egui::Shape::convex_polygon(quad, fill, Stroke::NONE));
        }
    }
    for (s, pieces) in series.iter().zip(runs).rev() {
        for pts in pieces {
            if pts.len() == 1 {
                p.circle_filled(pts[0], 2.5, s.color);
            } else {
                p.add(egui::Shape::line(pts, Stroke::new(2.0, s.color)));
            }
        }
    }
    if let Some(pos) = resp.hover_pos().filter(|h| plot.x_range().contains(h.x))
        && let Some(i) = (0..load.len()).min_by(|&a, &b| {
            (x(load[a].t) - pos.x)
                .abs()
                .total_cmp(&(x(load[b].t) - pos.x).abs())
        })
    {
        let lx = x(load[i].t);
        p.line_segment(
            [Pos2::new(lx, plot.top()), Pos2::new(lx, plot.bottom())],
            Stroke::new(1.0, MUTED),
        );
        let ago = now.saturating_sub(load[i].t);
        let mut tip = if ago < 15 {
            "now".to_string()
        } else {
            format!("{} ago", human_duration(ago))
        };
        for s in series.iter().rev() {
            if let Some(v) = s.values[i] {
                p.circle_filled(Pos2::new(lx, y(v)), 3.5, s.color);
            }
        }
        for s in series {
            let v = s.values[i].map_or("—".to_string(), &fmt);
            tip.push_str(&format!("\n{} {v}", s.name));
        }
        resp.on_hover_text(tip);
    }
}

/// Normal below 75 %, amber up to 90 %, red above.
fn load_color(percent: f32) -> Color32 {
    if percent >= 90.0 {
        DANGER
    } else if percent >= 75.0 {
        AMBER
    } else {
        MUTED
    }
}

/// "C:  7.0 GB free of 120 GB (94% used)", one disk per line.
fn disk_details(s: &crate::sysstat::SystemStats) -> String {
    use crate::sysstat::human_bytes;
    s.disks
        .iter()
        .map(|d| {
            let used = 100 - (d.free * 100 / d.total.max(1));
            format!(
                "{}  {} free of {} ({used}% used)",
                d.name,
                human_bytes(d.free),
                human_bytes(d.total)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Paint text on one line, cut with "…" when wider than `max_w`; `pos` is the left centre.
fn one_line(p: &egui::Painter, pos: Pos2, text: &str, size: f32, color: Color32, max_w: f32) {
    paint_job(
        p,
        pos,
        egui::text::LayoutJob::simple_singleline(
            text.to_string(),
            FontId::proportional(size),
            color,
        ),
        max_w,
    );
}

fn paint_job(p: &egui::Painter, pos: Pos2, mut job: egui::text::LayoutJob, max_w: f32) {
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(10.0));
    let galley = p.layout_job(job);
    let at = Pos2::new(pos.x, pos.y - galley.size().y / 2.0);
    p.galley(at, galley, TEXT);
}

/// What hovering the relay's address in the status bar tells: version, its
/// own updates, and what could be better. The flag: something needs a look
/// (update check failed, connections slow down after pauses).
fn relay_details(o: &Overview) -> (String, bool) {
    let u = &o.server_update;
    let ago = |t: u64| {
        format!(
            "{} ago",
            crate::util::human_duration(o.now.saturating_sub(t))
        )
    };
    let mut warn = false;
    let mut tip = format!("Relay server version {}", o.server_version);
    if let Some(fix) = &o.slow_after_pause_fix {
        warn = true;
        tip.push_str(&format!(
            "\nCan be faster: the relay's Linux slows connections down after every pause, so the picture after a click arrives later.\nRun once on the server (also shown in the web admin):\n{fix}"
        ));
    }
    match &u.source {
        Some(repo) => tip.push_str(&format!("\nUpdates itself from github.com/{repo} (hourly)")),
        None => tip.push_str("\nAutomatic updates are off"),
    }
    if u.checking {
        tip.push_str("\nChecking for updates…");
    } else if let Some(t) = u.last_check {
        warn |= !u.last_check_ok;
        tip.push_str(&format!(
            "\nLast check: {} — {}{}",
            ago(t),
            if u.last_check_ok { "" } else { "failed: " },
            u.last_check_result
        ));
    }
    match (u.last_update, &u.last_update_from) {
        (Some(t), Some(from)) => tip.push_str(&format!(
            "\nLast update: {} (from {from} to {})",
            ago(t),
            u.version
        )),
        (Some(t), None) => tip.push_str(&format!("\nLast update: {}", ago(t))),
        _ => tip.push_str("\nNot updated since it was installed"),
    }
    (tip, warn)
}

#[cfg(test)]
mod tests {

    #[test]
    fn main_window_fills_the_height_and_at_least_44_percent_of_the_width() {
        let frame = Vec2::new(2.0, 37.0);
        // Full HD: 44 % would be narrower than the built-in width, which stays.
        assert_eq!(
            main_window_size(Vec2::new(1920.0, 1080.0), frame),
            Vec2::new(1298.0, 1043.0)
        );
        // Wide or 4K screens: 44 % of the width.
        assert_eq!(
            main_window_size(Vec2::new(3840.0, 2160.0), frame),
            Vec2::new(1689.6, 2123.0)
        );
        assert_eq!(
            main_window_size(Vec2::new(5120.0, 1440.0), frame),
            Vec2::new(2252.8, 1403.0)
        );
        // Small screen: never wider than the screen, never below the minimum.
        assert_eq!(
            main_window_size(Vec2::new(1024.0, 768.0), frame),
            Vec2::new(1022.0, 731.0)
        );
        assert_eq!(main_window_size(Vec2::new(800.0, 480.0), frame), MAIN_MIN);
    }

    #[test]
    fn an_installed_update_starts_only_when_farlink_is_not_in_use() {
        let min = |m: u64| Duration::from_secs(m * 60);
        // Hidden in the tray, nothing open: at once.
        assert!(restart_for_update(true, false, true, min(0)));
        // Shown: only after 10 minutes untouched.
        assert!(!restart_for_update(true, false, false, min(9)));
        assert!(restart_for_update(true, false, false, min(10)));
        // A connection or a dialog open: never.
        assert!(!restart_for_update(true, true, true, min(60)));
        // Nothing installed: nothing to do.
        assert!(!restart_for_update(false, false, true, min(60)));
    }

    #[test]
    fn a_restart_starts_the_installed_program_looking_for_the_copy_again() {
        let cmd = restart_command("/usr/bin/farlink".into(), ["--tray".into()]);
        assert_eq!(cmd.get_program(), "/usr/bin/farlink");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--tray"]);
        let launcher = cmd
            .get_envs()
            .find(|(k, _)| *k == crate::update::LAUNCHER_ENV);
        assert_eq!(
            launcher,
            Some((std::ffi::OsStr::new(crate::update::LAUNCHER_ENV), None)),
            "removed, not passed on"
        );
        let restarted = cmd.get_envs().find(|(k, _)| *k == RESTART_ENV);
        assert_eq!(
            restarted,
            Some((
                std::ffi::OsStr::new(RESTART_ENV),
                Some(std::ffi::OsStr::new("1"))
            )),
            "the new app waits for this one to let go of the app lock"
        );
    }

    #[test]
    fn a_later_start_shows_the_window_and_opens_its_link() {
        use crate::instance::AppRequest;
        let ctx = egui::Context::default();
        let opts = ViewerOptions {
            screenshot: Some(PathBuf::from("unused.png")),
            demo: true,
            ..Default::default()
        };
        let mut app = ViewerApp::new(&ctx, opts);
        let (tx, rx) = std::sync::mpsc::channel();
        app.later_starts = Some(rx);
        app.hidden = true;
        tx.send(AppRequest::Show).unwrap();
        app.tray_step(&ctx);
        assert!(!app.hidden, "shown again");
        let before = app.cfg.recent_links.len();
        app.hidden = true;
        tx.send(AppRequest::Open("https://relay.invalid/g/sometoken".into()))
            .unwrap();
        app.tray_step(&ctx);
        assert!(!app.hidden);
        assert_eq!(
            app.cfg.recent_links.first().map(String::as_str),
            Some("https://relay.invalid/g/sometoken"),
            "the link is opened (was {before} recent links)"
        );
    }

    #[test]
    fn search_finds_online_computers_by_ip_address() {
        let ov = sample_overview();
        let find = |q: &str| {
            ov.machines
                .iter()
                .filter(|m| matches_search(m, &q.to_lowercase()))
                .map(|m| m.machine.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(find("192.168.10.21"), ["demo-office"]);
        assert_eq!(find("10.0.5."), ["demo-srv"]);
        assert_eq!(find("fd00::16"), ["demo-srv"], "IPv6 addresses count too");
        assert_eq!(find("reception"), ["demo-office"], "notes still found");
        assert_eq!(find("").len(), ov.machines.len());
        // An offline computer's last known addresses are not searched.
        let mut off = ov
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-office")
            .unwrap()
            .clone();
        off.online = false;
        assert!(!matches_search(&off, "192.168.10.21"));
    }

    #[test]
    fn list_shows_ipv4_addresses_or_else_one_ipv6() {
        use crate::sysstat::{NetIface, SystemStats};
        let iface = |name: &str, addrs: &[&str]| NetIface {
            name: name.into(),
            addrs: addrs.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        };
        let s = SystemStats {
            ifaces: vec![
                iface("eth0", &["192.168.1.5", "2001:db8::5"]),
                iface("wg0", &["10.8.0.2"]),
            ],
            ..Default::default()
        };
        assert_eq!(list_addrs(&s), "192.168.1.5, 10.8.0.2");
        let s = SystemStats {
            ifaces: vec![iface("eth0", &["2001:db8::5", "2001:db8::6"])],
            ..Default::default()
        };
        assert_eq!(list_addrs(&s), "2001:db8::5");
        assert_eq!(
            list_addrs(&SystemStats::default()),
            "",
            "older host: nothing next to the name"
        );
    }

    #[test]
    fn chart_lines_break_at_pauses_and_unknown_values() {
        let t = [0, 30, 60, 200, 230, 260, 290];
        let v = [
            Some(1.0),
            Some(2.0),
            Some(3.0),
            Some(4.0),
            None,
            Some(6.0),
            Some(7.0),
        ];
        let runs = chart_runs(&t, &v);
        assert_eq!(
            runs,
            vec![
                vec![(0, 1.0), (30, 2.0), (60, 3.0)],
                vec![(200, 4.0)],
                vec![(260, 6.0), (290, 7.0)]
            ]
        );
        assert!(
            chart_runs(&t, &[None; 7]).is_empty(),
            "older host: no network line at all"
        );
        assert!(chart_runs(&[], &[]).is_empty());
    }

    #[test]
    fn network_axis_ends_on_a_round_rate() {
        const K: f32 = 1024.0;
        assert_eq!(rate_axis_max(0.0), 10.0 * K, "quiet computer: 10 KB/s");
        assert_eq!(rate_axis_max(11.0 * K), 20.0 * K);
        assert_eq!(rate_axis_max(150.0 * K), 200.0 * K);
        assert_eq!(rate_axis_max(600.0 * K), 1000.0 * K);
        assert_eq!(rate_axis_max(2.4 * K * K), 5.0 * K * K);
        assert_eq!(rate_axis_max(5.0 * K * K), 5.0 * K * K, "already round");
        assert_eq!(
            crate::sysstat::human_rate(rate_axis_max(2.4 * K * K) as f64),
            "5.0 MB/s"
        );
        for top in [1.0, 900.0, 33.0 * K, 7.7 * K * K, 950.0 * K * K] {
            assert!(rate_axis_max(top) >= top, "{top} fits under the axis");
        }
    }

    #[test]
    fn uptime_reads_naturally() {
        assert_eq!(uptime_text(30), "up 0 min");
        assert_eq!(uptime_text(12 * 60 + 5), "up 12 min");
        assert_eq!(uptime_text(5 * 3600), "up 5 h");
        assert_eq!(uptime_text(5 * 3600 + 3 * 60), "up 5 h 3 min");
        assert_eq!(uptime_text(2 * 86_400 + 59), "up 2 d");
        assert_eq!(uptime_text(3 * 86_400 + 4 * 3600 + 12 * 60), "up 3 d 4 h");
    }

    #[test]
    fn sample_computers_have_ten_minutes_of_load() {
        let o = sample_overview();
        for m in &o.machines {
            if m.online {
                assert_eq!(m.load.len(), 21, "{}", m.machine.name);
                assert!(m.load.iter().all(|l| l.net.is_some()));
                assert_eq!(m.load.last().unwrap().t, o.now);
            } else {
                assert!(m.load.is_empty());
            }
        }
    }

    #[test]
    fn screenshot_names_are_safe_and_dated() {
        assert_eq!(
            screenshot_name("Office PC / 2", "Screen 1", 0),
            "farlink-Office-PC-2-Screen-1-1970-01-01_00-00-00"
        );
        assert_eq!(
            screenshot_name("", "", 1_795_000_000),
            "farlink-2026-11-18_11-06-40"
        );
        let f = Frame::filled(4, 3, [10, 20, 30, 255]);
        let p = save_screenshot(&f, "test", "s").unwrap();
        assert!(p.starts_with(std::env::temp_dir()));
        let img = image::open(&p).unwrap();
        assert_eq!((img.width(), img.height()), (4, 3));
        std::fs::remove_file(p).unwrap();
    }
    use super::*;

    // ---- file browser pane, driven through egui with real pointer/key events

    const PANE_W: f32 = 500.0;

    fn sample_dir(loading: bool) -> crate::net::RemoteDir {
        let entry = |n: &str, dir: bool| crate::proto::FsEntry {
            name: n.into(),
            path: format!("C:\\Users\\Me\\{n}"),
            is_dir: dir,
            size: 7,
            modified: 0,
        };
        crate::net::RemoteDir {
            path: "C:\\Users\\Me".into(),
            parent: Some("C:\\Users".into()),
            entries: vec![entry("Documents", true), entry("notes.txt", false)],
            error: None,
            loading,
        }
    }

    struct Pane {
        ctx: egui::Context,
        dir: crate::net::RemoteDir,
        sel: Option<crate::proto::FsEntry>,
        /// Where the extra bar (Upload/Download row) was put, last frame.
        bar_at: Option<Rect>,
    }

    impl Pane {
        fn new(dir: crate::net::RemoteDir) -> Self {
            Pane {
                ctx: egui::Context::default(),
                dir,
                sel: None,
                bar_at: None,
            }
        }

        /// One frame; returns the pane's action and what was drawn.
        fn frame(
            &mut self,
            events: Vec<egui::Event>,
        ) -> (Option<PaneAction>, Vec<egui::epaint::ClippedShape>) {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(PANE_W, 300.0))),
                events,
                ..Default::default()
            };
            let (mut action, mut bar_at) = (None, None);
            let mut out = self.ctx.run_ui(raw, |ui| {
                let bar = |ui: &mut egui::Ui| bar_at = Some(ui.label("BAR").rect);
                action = file_pane(
                    ui,
                    "remote",
                    "Remote",
                    &self.dir,
                    self.sel.as_ref(),
                    true,
                    bar,
                );
            });
            out.textures_delta.clear();
            self.bar_at = bar_at;
            (action, out.shapes)
        }

        fn click(&mut self, p: Pos2) -> Option<PaneAction> {
            use egui::{Event, Modifiers, PointerButton};
            self.frame(vec![Event::PointerMoved(p)]);
            self.frame(vec![Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }]);
            let (a, _) = self.frame(vec![Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }]);
            a
        }

        fn key(&mut self, key: egui::Key) -> Option<PaneAction> {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }])
            .0
        }

        fn text_pos(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Pos2> {
            shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.galley.text().contains(needle) => Some(t.pos),
                _ => None,
            })
        }

        /// Middle of the drawn path text.
        fn path_at(&mut self) -> Pos2 {
            let (_, shapes) = self.frame(vec![]);
            Self::text_pos(&shapes, "Users").expect("path shown") + Vec2::new(30.0, 8.0)
        }
    }

    #[test]
    fn clicking_the_path_lets_you_type_a_folder() {
        let mut p = Pane::new(sample_dir(false));
        let at = p.path_at();
        assert!(p.click(at).is_none());
        p.frame(vec![]);
        // The whole path is selected, so typing replaces it.
        p.frame(vec![egui::Event::Text("D:\\Work".into())]);
        match p.key(egui::Key::Enter) {
            Some(PaneAction::Open(path)) => assert_eq!(path, "D:\\Work"),
            _ => panic!("Enter should open the typed folder"),
        }
        // Back to a plain path afterwards.
        p.frame(vec![]);
        assert!(Pane::text_pos(&p.frame(vec![]).1, "Users").is_some());
    }

    #[test]
    fn long_paths_keep_their_end() {
        let w = |t: &str| t.chars().count() as f32 * 10.0;
        assert_eq!(tail_that_fits("/a/b", 100.0, w), "/a/b");
        assert_eq!(
            tail_that_fits("/home/artem/projects", 100.0, w),
            "…/projects"
        );
        assert_eq!(
            tail_that_fits("/home/artem/projects", 100.0, w)
                .chars()
                .count(),
            10
        );
        assert_eq!(tail_that_fits("ünïcødé/päth", 60.0, w), "…/päth");
        assert_eq!(tail_that_fits("abc", 5.0, w), "…");
    }

    #[test]
    fn a_long_path_shows_its_end_in_the_pane() {
        let mut dir = sample_dir(false);
        dir.path = format!("/very{}/last-folder", "/long".repeat(40));
        let mut p = Pane::new(dir);
        let (_, shapes) = p.frame(vec![]);
        let shown = shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Text(t) if t.galley.text().ends_with("last-folder") => {
                Some(t.galley.text().to_string())
            }
            _ => None,
        });
        assert!(
            shown.is_some_and(|t| t.starts_with('…')),
            "the end of the path is shown"
        );
    }

    #[test]
    fn the_whole_path_row_is_clickable() {
        let mut p = Pane::new(sample_dir(false));
        let at = p.path_at();
        // Far right of the row, well past the short path text, left of the refresh icon.
        p.click(Pos2::new(PANE_W - 60.0, at.y));
        p.frame(vec![]);
        p.frame(vec![egui::Event::Text("E:\\".into())]);
        assert!(matches!(p.key(egui::Key::Enter), Some(PaneAction::Open(x)) if x == "E:\\"));
    }

    #[test]
    fn escape_leaves_the_path_alone() {
        let mut p = Pane::new(sample_dir(false));
        let at = p.path_at();
        p.click(at);
        p.frame(vec![]);
        p.frame(vec![egui::Event::Text("nowhere".into())]);
        assert!(p.key(egui::Key::Escape).is_none());
        assert!(p.key(egui::Key::Enter).is_none(), "editing has ended");
    }

    #[test]
    fn refresh_button_sits_at_the_right_border_and_reloads() {
        let mut p = Pane::new(sample_dir(false));
        let at = p.path_at();
        match p.click(Pos2::new(PANE_W - 14.0, at.y)) {
            Some(PaneAction::Open(path)) => assert_eq!(path, "C:\\Users\\Me"),
            _ => panic!("the button at the right border refreshes the folder"),
        }
        // While loading, the same place still works (it shows a spinner).
        let mut p = Pane::new(sample_dir(true));
        assert!(matches!(
            p.click(Pos2::new(PANE_W - 14.0, at.y)),
            Some(PaneAction::Open(_))
        ));
    }

    #[test]
    fn selecting_a_row_does_not_move_its_name() {
        let mut p = Pane::new(sample_dir(false));
        let before = Pane::text_pos(&p.frame(vec![]).1, "Documents").unwrap();
        p.sel = Some(p.dir.entries[0].clone());
        let after = Pane::text_pos(&p.frame(vec![]).1, "Documents").unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn action_bar_is_between_the_path_and_the_list() {
        let mut p = Pane::new(sample_dir(false));
        let (_, shapes) = p.frame(vec![]);
        let bar = p.bar_at.expect("bar drawn");
        let path = Pane::text_pos(&shapes, "Users").unwrap();
        let first = Pane::text_pos(&shapes, "Documents").unwrap();
        assert!(
            path.y < bar.top() && bar.bottom() < first.y,
            "path {path:?}, bar {bar:?}, list {first:?}"
        );
    }

    #[test]
    fn the_app_stays_dark_on_a_light_system_theme() {
        let ctx = egui::Context::default();
        style(&ctx);
        for system in [egui::Theme::Light, egui::Theme::Dark] {
            let input = egui::RawInput {
                system_theme: Some(system),
                ..Default::default()
            };
            let mut seen = None;
            let mut out = ctx.run_ui(input, |ui| {
                let v = ui.visuals();
                seen = Some((
                    v.dark_mode,
                    v.panel_fill,
                    v.override_text_color,
                    v.widgets.inactive.weak_bg_fill,
                    ui.spacing().item_spacing,
                ));
            });
            out.textures_delta.clear();
            assert_eq!(ctx.theme(), egui::Theme::Dark, "system theme {system:?}");
            assert_eq!(
                seen,
                Some((true, PANEL, Some(TEXT), PANEL2, Vec2::new(8.0, 7.0))),
                "system theme {system:?}"
            );
        }
    }

    #[test]
    fn ctrl_plus_and_minus_do_not_resize_the_app() {
        let ctx = egui::Context::default();
        style(&ctx);
        for key in [egui::Key::Plus, egui::Key::Equals, egui::Key::Minus] {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            };
            ctx.run_ui(input, |_| {}).textures_delta.clear();
            // A new zoom takes effect from the next frame.
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
            assert_eq!(ctx.zoom_factor(), 1.0, "{key:?}");
        }
    }

    #[test]
    fn text_is_drawn_a_fifth_bigger() {
        let height = |styled: bool| {
            let ctx = egui::Context::default();
            if styled {
                style(&ctx);
            }
            let mut h = 0.0;
            for _ in 0..2 {
                // Fonts take effect from the next frame.
                let mut out = ctx.run_ui(Default::default(), |ui| {
                    h = ui
                        .painter()
                        .layout_no_wrap("Hg".into(), FontId::proportional(20.0), TEXT)
                        .size()
                        .y;
                });
                out.textures_delta.clear();
            }
            h
        };
        let ratio = height(true) / height(false);
        assert!((ratio - TEXT_SCALE).abs() < 0.05, "ratio {ratio}");
    }

    fn rect() -> Rect {
        Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(200.0, 100.0))
    }

    #[test]
    fn pointer_maps_to_monitor_fractions() {
        let mut prev = egui::Modifiers::default();
        let evs = vec![
            egui::Event::PointerMoved(Pos2::new(150.0, 75.0)),
            egui::Event::PointerMoved(Pos2::new(200.0, 100.0)),
            egui::Event::PointerMoved(Pos2::new(900.0, 900.0)), // outside: ignored
        ];
        let out = map_events(
            &evs,
            rect(),
            rect(),
            1,
            &mut prev,
            &mut false,
            egui::Modifiers::default(),
            true,
        );
        assert_eq!(
            out,
            vec![InputEvent::MouseMove {
                mon: 1,
                x: 0.5,
                y: 0.5
            }],
            "only the last move inside is sent"
        );
    }

    #[test]
    fn clicks_outside_are_ignored_but_releases_kept() {
        let mut prev = egui::Modifiers::default();
        let press_out = egui::Event::PointerButton {
            pos: Pos2::new(0.0, 0.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        };
        let release_out = egui::Event::PointerButton {
            pos: Pos2::new(0.0, 0.0),
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: Default::default(),
        };
        let out = map_events(
            &[press_out, release_out],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(
            out,
            vec![InputEvent::MouseButton {
                mon: 0,
                x: 0.0,
                y: 0.0,
                button: MouseButton::Right,
                down: false
            }]
        );
    }

    #[test]
    fn ctrl_shift_click_pings_instead_of_clicking() {
        let mut prev = egui::Modifiers::default();
        let both = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let at = rect().center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: both,
        };
        let out = map_events(
            &[button(true), button(false)],
            rect(),
            rect(),
            1,
            &mut prev,
            &mut false,
            both,
            false,
        );
        assert_eq!(
            out,
            vec![InputEvent::Ping {
                mon: 1,
                x: 0.5,
                y: 0.5
            }],
            "one ping, no click"
        );
        // Outside the picture: nothing.
        let out_press = egui::Event::PointerButton {
            pos: Pos2::new(-5.0, -5.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: both,
        };
        assert!(
            map_events(
                &[out_press],
                rect(),
                rect(),
                1,
                &mut prev,
                &mut false,
                both,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn only_ctrl_shift_left_click_pings() {
        let mut prev = egui::Modifiers::default();
        let at = rect().center();
        let press = |button, modifiers| egui::Event::PointerButton {
            pos: at,
            button,
            pressed: true,
            modifiers,
        };
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let pinged = |ev: egui::Event, prev: &mut egui::Modifiers| {
            map_events(
                &[ev],
                rect(),
                rect(),
                0,
                prev,
                &mut false,
                Default::default(),
                false,
            )
            .iter()
            .any(|e| matches!(e, InputEvent::Ping { .. }))
        };
        assert!(
            !pinged(
                press(egui::PointerButton::Primary, Default::default()),
                &mut prev
            ),
            "plain click"
        );
        assert!(!pinged(
            press(
                egui::PointerButton::Primary,
                egui::Modifiers {
                    ctrl: true,
                    command: true,
                    ..Default::default()
                }
            ),
            &mut prev
        ));
        assert!(!pinged(
            press(
                egui::PointerButton::Primary,
                egui::Modifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            &mut prev
        ));
        assert!(
            !pinged(
                press(
                    egui::PointerButton::Primary,
                    egui::Modifiers {
                        alt: true,
                        ..ctrl_shift
                    }
                ),
                &mut prev
            ),
            "Ctrl+Alt+Shift"
        );
        assert!(
            !pinged(press(egui::PointerButton::Secondary, ctrl_shift), &mut prev),
            "right button"
        );
        // A Ctrl+Shift right click is still an ordinary click.
        let out = map_events(
            &[press(egui::PointerButton::Secondary, ctrl_shift)],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            false,
        );
        assert!(
            matches!(
                out[..],
                [InputEvent::MouseButton {
                    button: MouseButton::Right,
                    down: true,
                    ..
                }]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn the_windows_key_goes_as_meta_and_makes_letters_shortcuts() {
        let mut prev = egui::Modifiers::default();
        let mut meta = false;
        let key = |k, pressed| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        let k = |name: &str, down| InputEvent::Key {
            key: name.into(),
            down,
        };
        let mut map = |evs: &[egui::Event], meta: &mut bool| {
            map_events(
                evs,
                rect(),
                rect(),
                0,
                &mut prev,
                meta,
                Default::default(),
                true,
            )
        };

        assert_eq!(remote_key(egui::Key::SuperLeft), Some(("Meta", false)));
        assert_eq!(remote_key(egui::Key::SuperRight), Some(("Meta", false)));
        // Win+R: the R is a key, its text is not typed.
        let out = map(
            &[
                key(egui::Key::SuperLeft, true),
                key(egui::Key::R, true),
                egui::Event::Text("r".into()),
                key(egui::Key::R, false),
            ],
            &mut meta,
        );
        assert_eq!(out, vec![k("Meta", true), k("R", true), k("R", false)]);
        assert!(meta);
        // Held down: repeats are not sent again.
        assert!(map(&[key(egui::Key::SuperLeft, true)], &mut meta).is_empty());
        let out = map(&[key(egui::Key::SuperLeft, false)], &mut meta);
        assert_eq!(out, vec![k("Meta", false)]);
        assert!(!meta);
        // Let go: letters are text again.
        let out = map(
            &[key(egui::Key::R, true), egui::Event::Text("r".into())],
            &mut meta,
        );
        assert_eq!(out, vec![InputEvent::Text { text: "r".into() }]);
        // Already down from the Windows hook: the window's own event is not sent twice.
        let mut meta = true;
        assert!(map(&[key(egui::Key::SuperLeft, true)], &mut meta).is_empty());
        // Not this window's keyboard: nothing.
        let mut meta = false;
        assert!(
            map_events(
                &[key(egui::Key::SuperLeft, true)],
                rect(),
                rect(),
                0,
                &mut prev,
                &mut meta,
                Default::default(),
                false
            )
            .is_empty()
        );
        assert!(!meta);
    }

    /// How soon egui wants the next frame after one that drew `f` with
    /// the main window (not) focused.
    fn next_frame(focused: bool, mut f: impl FnMut(&mut egui::Ui)) -> Duration {
        let ctx = egui::Context::default();
        let mut next = Duration::ZERO;
        // The first frames settle (fonts, sizes) and ask for more by themselves.
        for n in 0..6 {
            let mut raw = egui::RawInput {
                time: Some(n as f64),
                ..Default::default()
            };
            raw.viewports
                .entry(ViewportId::ROOT)
                .or_default()
                .focused = Some(focused);
            let mut out = ctx.run_ui(raw, |ui| {
                let used = any_window_focused(ui.ctx());
                note_in_use(ui.ctx(), used);
                f(ui);
            });
            out.textures_delta.clear();
            next = out.viewport_output[&ViewportId::ROOT].repaint_delay;
        }
        next
    }

    #[test]
    fn nothing_is_animated_in_the_background() {
        assert_eq!(next_frame(true, spinner), Duration::ZERO);
        assert_eq!(next_frame(false, spinner), Duration::MAX);
        let animated = |ui: &mut egui::Ui| animate(ui.ctx(), ANIMATION_FRAME);
        assert!(next_frame(true, animated) <= ANIMATION_FRAME);
        assert_eq!(next_frame(false, animated), Duration::MAX);
    }

    #[test]
    fn remote_pictures_are_drawn_at_once_only_while_the_app_is_in_use() {
        let news = |ui: &mut egui::Ui| repaint_for_session(ui.ctx());
        assert_eq!(next_frame(true, news), Duration::ZERO);
        let slow = next_frame(false, news);
        assert!(slow > BACKGROUND_FRAME / 2 && slow <= BACKGROUND_FRAME, "{slow:?}");
    }

    /// A demo app with nothing open, and its first online computer.
    fn idle_app(ctx: &egui::Context) -> (ViewerApp, MachineSummary) {
        let opts = ViewerOptions {
            screenshot: Some(PathBuf::from("unused.png")),
            demo: true,
            ..Default::default()
        };
        let mut app = ViewerApp::new(ctx, opts);
        app.sessions.clear();
        app.preview = None;
        app.job_preview = None;
        let mv = app.overview.as_ref().unwrap().machines.iter();
        let m = mv.clone().find(|m| m.online && !m.machine.monitors.is_empty());
        let m = m.unwrap().machine.clone();
        app.selected = Some(m.id.clone());
        (app, m)
    }

    /// One frame of the main window, (not) focused, as eframe runs it.
    fn main_frame(
        ctx: &egui::Context,
        app: &mut ViewerApp,
        focused: bool,
        mut f: impl FnMut(&mut ViewerApp, &mut egui::Ui),
    ) -> Duration {
        let mut raw = egui::RawInput::default();
        raw.viewports.entry(ViewportId::ROOT).or_default().focused = Some(focused);
        let mut out = ctx.run_ui(raw, |ui| {
            app.update_in_use(ui.ctx());
            f(app, ui);
        });
        out.textures_delta.clear();
        out.viewport_output[&ViewportId::ROOT].repaint_delay
    }

    #[test]
    fn previews_are_fetched_only_while_the_app_is_in_use() {
        let ctx = egui::Context::default();
        let (mut app, _) = idle_app(&ctx);
        let step = |app: &mut ViewerApp, ui: &mut egui::Ui| app.preview_step(ui.ctx());
        main_frame(&ctx, &mut app, false, step);
        assert!(app.job_preview.is_none(), "nothing is asked in the background");
        main_frame(&ctx, &mut app, true, step);
        assert!(app.job_preview.is_some(), "asked as soon as the focus is back");
    }

    #[test]
    fn the_loading_animation_runs_only_while_a_picture_can_come() {
        let ctx = egui::Context::default();
        let (mut app, m) = idle_app(&ctx);
        let settled = |app: &mut ViewerApp, focused: bool| {
            let draw = |app: &mut ViewerApp, ui: &mut egui::Ui| {
                app.screens_card(ui, &m, true);
            };
            (0..6).map(|_| main_frame(&ctx, app, focused, draw)).last().unwrap()
        };
        assert!(settled(&mut app, true) <= ANIMATION_FRAME, "waiting for a preview");
        assert_eq!(settled(&mut app, false), Duration::MAX, "still in the background");
        // Files only: no picture will ever come, so nothing to wait for.
        let mut s = demo_session(1, Some(&m.id), &ViewerConfig::default());
        s.files_only = true;
        app.sessions.push(s);
        assert_eq!(settled(&mut app, true), Duration::MAX, "files only");
        app.sessions[0].files_only = false;
        assert!(settled(&mut app, true) <= ANIMATION_FRAME, "screens on their way");
    }

    #[test]
    fn the_mouse_over_a_remote_picture_counts_as_use_for_a_moment() {
        let ctx = egui::Context::default();
        let (mut app, m) = idle_app(&ctx);
        app.sessions
            .push(demo_session(1, Some(&m.id), &ViewerConfig::default()));
        let used = |app: &mut ViewerApp, focused: bool| {
            main_frame(&ctx, app, focused, |_, _| ());
            app_in_use(&ctx)
        };
        assert!(used(&mut app, true));
        assert!(!used(&mut app, false));
        // The mouse moves over the picture of a window without focus.
        let s = &mut app.sessions[0];
        let mon = MonitorInfo {
            index: 0,
            name: "Screen 1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        };
        let window = egui::Context::default();
        let picture = |s: &mut OpenSession, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let r = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 540.0));
            let mut out = window.run_ui(raw, |ui| {
                screen_picture(ui, s, &mon, egui::TextureId::default(), r, r, true, true)
            });
            out.textures_delta.clear();
        };
        picture(s, vec![]);
        assert!(s.mouse_used.is_none(), "a resting mouse is no use");
        picture(s, vec![egui::Event::PointerMoved(Pos2::new(100.0, 100.0))]);
        assert!(s.mouse_used.is_some());
        assert!(used(&mut app, false));
        // Over: back to the background.
        app.sessions[0].mouse_used = Instant::now().checked_sub(MOUSE_USE);
        assert!(!used(&mut app, false));
    }

    #[test]
    fn the_keyboard_is_held_only_while_the_mouse_is_on_a_focused_picture() {
        let mut s = demo_session(1, None, &ViewerConfig::default());
        // Unfocused or off the picture: not even tried.
        hold_keyboard(&mut s, 1, false, true);
        hold_keyboard(&mut s, 1, true, false);
        assert!(s.hold.is_none() && s.hold_failed.is_none());
        hold_keyboard(&mut s, 0, true, true);
        if cfg!(windows) {
            // The Windows key hook always installs.
            assert_eq!(s.hold.as_ref().map(|(m, _)| *m), Some(0));
            assert!(s.hold_seen);
            // Another window of the same session takes it over.
            hold_keyboard(&mut s, 1, true, true);
            assert_eq!(s.hold.as_ref().map(|(m, _)| *m), Some(1));
            // A short focus blip keeps it; the mouse leaving gives it back.
            hold_keyboard(&mut s, 1, false, true);
            assert!(s.hold.is_some());
            hold_keyboard(&mut s, 1, false, false);
            assert!(s.hold.is_none());
            // The hook let go of the Windows key itself.
            s.hold = crate::keygrab::KeyboardHold::start(None, |_| {}).map(|h| (0, h));
            s.meta = true;
            s.release_hold();
            assert!(s.hold.is_none() && !s.meta);
        } else {
            // No X display in tests: holding fails, and is not tried again
            // until the mouse leaves the picture.
            assert!(s.hold.is_none());
            assert_eq!(s.hold_failed, Some(0));
            hold_keyboard(&mut s, 0, true, false);
            assert_eq!(s.hold_failed, None);
            // Nothing held, so nothing is let go.
            s.meta = true;
            s.release_hold();
            assert!(s.meta);
        }
    }

    #[test]
    fn keys_text_and_modifiers() {
        let mut prev = egui::Modifiers::default();
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let key = |k, m| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        };
        // Plain letter: arrives as text, not as a key.
        let out = map_events(
            &[
                key(egui::Key::A, Default::default()),
                egui::Event::Text("a".into()),
                key(egui::Key::Enter, Default::default()),
            ],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(
            out,
            vec![
                InputEvent::Text { text: "a".into() },
                InputEvent::Key {
                    key: "Enter".into(),
                    down: true
                }
            ]
        );
        // Ctrl pressed: modifier goes down, Ctrl+S sent as key.
        let out = map_events(
            &[key(egui::Key::S, ctrl)],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            ctrl,
            true,
        );
        assert_eq!(
            out,
            vec![
                InputEvent::Key {
                    key: "Control".into(),
                    down: true
                },
                InputEvent::Key {
                    key: "S".into(),
                    down: true
                }
            ]
        );
        // Ctrl released.
        let out = map_events(
            &[],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(
            out,
            vec![InputEvent::Key {
                key: "Control".into(),
                down: false
            }]
        );
        // Copy shortcut becomes C.
        let out = map_events(
            &[egui::Event::Copy],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(out.len(), 2);
        // No keyboard when window not focused.
        assert!(
            map_events(
                &[egui::Event::Text("x".into())],
                rect(),
                rect(),
                0,
                &mut prev,
                &mut false,
                Default::default(),
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn arrows_and_wheel() {
        assert_eq!(remote_key(egui::Key::ArrowLeft), Some(("ArrowLeft", false)));
        assert_eq!(remote_key(egui::Key::Num5), Some(("5", true)));
        assert_eq!(remote_key(egui::Key::F5), Some(("F5", false)));
        let mut prev = egui::Modifiers::default();
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::new(0.0, 2.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        };
        let out = map_events(
            &[wheel],
            rect(),
            rect(),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(out, vec![InputEvent::Scroll { dx: 0.0, dy: 2.0 }]);
    }

    #[test]
    fn scrolled_away_parts_take_no_clicks() {
        // Picture scrolled so only its right half is on screen.
        let visible = Rect::from_min_max(Pos2::new(200.0, 50.0), Pos2::new(300.0, 150.0));
        let mut prev = egui::Modifiers::default();
        let press = |x: f32| egui::Event::PointerButton {
            pos: Pos2::new(x, 100.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        };
        let out = map_events(
            &[press(150.0), press(250.0)],
            rect(),
            visible,
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(
            out,
            vec![InputEvent::MouseButton {
                mon: 0,
                x: 0.75,
                y: 0.5,
                button: MouseButton::Left,
                down: true
            }]
        );
    }

    #[test]
    fn original_size_window_fits_the_screen() {
        let mon = MonitorInfo {
            index: 0,
            name: String::new(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            primary: true,
        };
        assert_eq!(
            original_window_size(&mon, 1.0, Some(Vec2::new(1920.0, 1080.0)), true),
            Vec2::new(1280.0, 756.0)
        );
        assert_eq!(
            original_window_size(&mon, 2.0, None, true),
            Vec2::new(640.0, 396.0)
        );
        let big = MonitorInfo {
            width: 3840,
            height: 2160,
            ..mon
        };
        assert_eq!(
            original_window_size(&big, 1.0, Some(Vec2::new(1920.0, 1080.0)), true),
            Vec2::new(1920.0, 1020.0)
        );
    }

    #[test]
    fn original_size_window_without_controls_is_just_the_screen() {
        let mon = MonitorInfo {
            index: 0,
            name: String::new(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            primary: true,
        };
        assert_eq!(
            original_window_size(&mon, 1.0, Some(Vec2::new(1920.0, 1080.0)), false),
            Vec2::new(1280.0, 720.0)
        );
    }

    #[test]
    fn the_file_browser_starts_where_it_was_or_somewhere_sensible() {
        use crate::net::RemoteDir;
        use crate::proto::FsEntry;
        let entry = |p: &str| FsEntry {
            name: p.into(),
            path: p.into(),
            is_dir: true,
            size: 0,
            modified: 0,
        };
        // This computer: the remembered folder while it exists, else home (or the root).
        let tmp = std::env::temp_dir().display().to_string();
        assert_eq!(local_start(Some(&tmp)), tmp);
        let fallback = local_start(Some("/no/such/folder/anywhere"));
        assert_eq!(fallback, local_start(None));
        assert!(fallback.is_empty() || std::path::Path::new(&fallback).is_dir());

        // The primary disk: C: on Windows (else the first drive), / elsewhere.
        assert_eq!(
            primary_disk(&[entry("A:\\"), entry("C:\\"), entry("D:\\")]).as_deref(),
            Some("C:\\")
        );
        assert_eq!(
            primary_disk(&[entry("D:\\"), entry("E:\\")]).as_deref(),
            Some("D:\\")
        );
        assert_eq!(
            primary_disk(&[entry("/home/anna"), entry("/")]).as_deref(),
            Some("/")
        );
        assert_eq!(primary_disk(&[]), None);

        let listing = |path: &str, entries: Vec<FsEntry>, error: Option<&str>| RemoteDir {
            path: path.into(),
            parent: None,
            entries,
            error: error.map(str::to_string),
            loading: false,
        };
        // Nothing remembered: the drives are asked for, then the primary disk.
        let side = |dir: &str| FilesSide {
            dir: dir.into(),
            show_hidden: true,
        };
        let mut fv = FilesView::new(&FilesSide::default(), &FilesSide::default());
        assert!(!fv.local_hidden && !fv.remote_hidden);
        assert_eq!(fv.first_remote_path(), "");
        assert_eq!(
            fv.remote_start_step(&RemoteDir {
                loading: true,
                ..Default::default()
            }),
            None,
            "still waiting"
        );
        assert_eq!(
            fv.remote_start_step(&listing("", vec![entry("C:\\"), entry("D:\\")], None))
                .as_deref(),
            Some("C:\\")
        );
        assert_eq!(fv.remote_start, RemoteStart::Done);
        assert_eq!(
            fv.remote_start_step(&listing("", vec![entry("C:\\")], None)),
            None,
            "going to the drives later stays there"
        );

        // A remembered folder that still exists is simply opened.
        let mut fv = FilesView::new(&FilesSide::default(), &side("D:\\Work"));
        assert!(
            fv.remote_hidden && !fv.local_hidden,
            "hidden files are remembered per side"
        );
        assert_eq!(fv.first_remote_path(), "D:\\Work");
        assert_eq!(
            fv.remote_start_step(&listing("D:\\Work", vec![], None)),
            None
        );
        assert_eq!(fv.remote_start, RemoteStart::Done);

        // One that is gone: drives, then the primary disk.
        let mut fv = FilesView::new(&FilesSide::default(), &side("D:\\Gone"));
        assert_eq!(
            fv.remote_start_step(&listing("D:\\Gone", vec![], Some("not found")))
                .as_deref(),
            Some("")
        );
        assert_eq!(
            fv.remote_start_step(&listing("", vec![entry("C:\\")], None))
                .as_deref(),
            Some("C:\\")
        );
    }

    #[test]
    fn maximised_windows_leave_full_screen_maximised() {
        let mut max = HashSet::new();
        assert_eq!(
            fullscreen_commands(false, true, 1, &mut max),
            vec![
                ViewportCommand::Maximized(false),
                ViewportCommand::Fullscreen(true)
            ]
        );
        assert_eq!(
            fullscreen_commands(true, false, 1, &mut max),
            vec![
                ViewportCommand::Fullscreen(false),
                ViewportCommand::Maximized(true)
            ]
        );
        assert!(max.is_empty());
        assert_eq!(
            fullscreen_commands(false, false, 1, &mut max),
            vec![ViewportCommand::Fullscreen(true)]
        );
        assert_eq!(
            fullscreen_commands(true, false, 1, &mut max),
            vec![ViewportCommand::Fullscreen(false)]
        );
    }

    fn demo_session(id: u64, machine_id: Option<&str>, cfg: &ViewerConfig) -> OpenSession {
        let handle = SessionHandle::start(
            crate::net::Target::Demo,
            Quality::default(),
            false,
            Arc::new(|| {}),
        );
        OpenSession::new(
            id,
            handle,
            machine_id.map(str::to_string),
            format!("PC {id}"),
            Quality::default(),
            cfg,
        )
    }

    #[test]
    fn controls_are_hidden_or_shown_per_computer() {
        let mut cfg = ViewerConfig::default();
        cfg.set_controls_hidden("m1", true);
        let mut sessions = vec![
            demo_session(1, Some("m1"), &cfg),
            demo_session(2, Some("m2"), &cfg),
            demo_session(3, None, &cfg),
            demo_session(4, Some("m2"), &cfg),
        ];
        assert!(sessions[0].controls_hidden, "m1 hid them last time");
        assert!(!sessions[1].controls_hidden, "shown by default");
        assert!(
            !sessions[2].controls_hidden && !sessions[2].controls_loaded,
            "a link's key comes once live"
        );

        // A temporary link reads its computer's choice once the key is known, and only once.
        cfg.set_controls_hidden("host:pc", true);
        sessions[2].load_controls(&cfg);
        assert!(!sessions[2].controls_hidden, "no key yet");
        sessions[2].key = Some("host:pc".into());
        sessions[2].load_controls(&cfg);
        assert!(sessions[2].controls_hidden);
        sessions[2].controls_hidden = false;
        sessions[2].load_controls(&cfg);
        assert!(
            !sessions[2].controls_hidden,
            "a switch made in the window stays"
        );

        // Hiding them on m2 hides them in m2's connections only, and is remembered.
        assert!(apply_hidden_controls(&mut sessions, &mut cfg, "m2", true));
        assert!(sessions[1].controls_hidden && sessions[3].controls_hidden);
        assert!(
            sessions[0].controls_hidden && !sessions[2].controls_hidden,
            "others untouched"
        );
        assert!(cfg.controls_hidden("m2"));
        assert!(
            !apply_hidden_controls(&mut sessions, &mut cfg, "m2", true),
            "nothing new to save"
        );
        assert!(
            demo_session(5, Some("m2"), &cfg).controls_hidden,
            "the next connection starts hidden"
        );

        assert!(apply_hidden_controls(&mut sessions, &mut cfg, "m1", false));
        assert!(!sessions[0].controls_hidden && sessions[1].controls_hidden);
        assert!(!demo_session(6, Some("m1"), &cfg).controls_hidden);
    }

    #[test]
    fn located_computers_stay_highlighted_for_the_rest_of_their_time() {
        let mut o = sample_overview();
        let now = Instant::now();
        let mut until = HashMap::new();
        assert!(
            update_located(&mut until, &o, now).is_empty(),
            "nobody located"
        );
        o.machines[0].located = Some(10);
        o.machines[1].located = Some(crate::proto::LOCATE_SHOWN_SECS);
        let first = o.machines[0].machine.id.clone();
        assert_eq!(
            update_located(&mut until, &o, now),
            vec![first.clone()],
            "time is up for the second one"
        );
        assert_eq!(
            until[&first],
            now + Duration::from_secs(20),
            "30 s from the click, not from now"
        );
        // The next refresh: still located, but not new (no second toast or scroll).
        o.machines[0].located = Some(15);
        assert!(update_located(&mut until, &o, now + Duration::from_secs(5)).is_empty());
        // Clicked again later: highlighted longer.
        o.machines[0].located = Some(0);
        update_located(&mut until, &o, now + Duration::from_secs(25));
        assert_eq!(until[&first], now + Duration::from_secs(55));
        // Gone from the overview and its time over: forgotten, so a new click is news again.
        o.machines[0].located = None;
        assert!(update_located(&mut until, &o, now + Duration::from_secs(60)).is_empty());
        assert!(until.is_empty());
        o.machines[0].located = Some(1);
        assert_eq!(
            update_located(&mut until, &o, now + Duration::from_secs(61)),
            vec![first]
        );
    }

    #[test]
    fn closing_a_screen_window_disconnects() {
        let cfg = ViewerConfig::default();
        let mut s = demo_session(1, Some("m1"), &cfg);
        let mon = MonitorInfo {
            index: 0,
            name: "Screen 1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        };
        let mut layouts = LayoutStore::default();
        let ctx = egui::Context::default();
        let mut frame = |close: bool| {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 600.0))),
                ..Default::default()
            };
            if close {
                let info = egui::ViewportInfo {
                    events: vec![egui::ViewportEvent::Close],
                    ..Default::default()
                };
                raw.viewports.insert(ViewportId::ROOT, info);
            }
            let mut result = MonitorResult::Nothing;
            let mut out = ctx.run_ui(raw, |ui| {
                result = monitor_window(ui, &mut s, &mon, "m1", "fp", &mut layouts)
            });
            out.textures_delta.clear();
            result
        };
        assert!(
            !matches!(frame(false), MonitorResult::Disconnect),
            "an open window stays connected"
        );
        assert!(
            matches!(frame(true), MonitorResult::Disconnect),
            "× ends the whole connection"
        );
    }

    /// Keys pressed in a focused screen window (controlling), frame after
    /// frame as egui gets them, and what goes to the remote computer.
    fn keys_sent_by_a_screen_window(
        frames: &[Vec<egui::Event>],
        modifiers: &[egui::Modifiers],
    ) -> Vec<InputEvent> {
        let (sent, results) = screen_window_with_keys(frames, modifiers);
        let clicked: Vec<_> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| !matches!(r, MonitorResult::Nothing))
            .map(|(i, r)| format!("frame {i}: {r:?}"))
            .collect();
        assert!(
            clicked.is_empty(),
            "no button of the bar was clicked: {clicked:?}"
        );
        sent
    }

    /// Runs a controlling screen window (controls shown) through `frames`:
    /// the input it sends and what each frame asked for (Disconnect...).
    fn screen_window_with_keys(
        frames: &[Vec<egui::Event>],
        modifiers: &[egui::Modifiers],
    ) -> (Vec<InputEvent>, Vec<MonitorResult>) {
        let (handle, mut rx) = SessionHandle::recording(false);
        let mut s = OpenSession::new(
            1,
            handle,
            Some("m1".into()),
            "PC".into(),
            Quality::default(),
            &ViewerConfig::default(),
        );
        let mon = MonitorInfo {
            index: 0,
            name: "Screen 1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        };
        let ctx = egui::Context::default();
        let tex = ctx.load_texture(
            "screen",
            egui::ColorImage::filled([4, 4], Color32::GRAY),
            Default::default(),
        );
        s.textures.insert(0, (tex, 0));
        let mut layouts = LayoutStore::default();
        let mut results = Vec::new();
        for (i, events) in frames.iter().enumerate() {
            let held = modifiers.get(i).copied().unwrap_or_default();
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 600.0))),
                events: std::iter::once(egui::Event::ModifiersChanged(held))
                    .chain(events.iter().cloned())
                    .collect(),
                focused: true,
                ..Default::default()
            };
            raw.viewports.insert(
                ViewportId::ROOT,
                egui::ViewportInfo {
                    focused: Some(true),
                    ..Default::default()
                },
            );
            let mut result = MonitorResult::Nothing;
            let mut out = ctx.run_ui(raw, |ui| {
                result = monitor_window(ui, &mut s, &mon, "m1", "fp", &mut layouts)
            });
            out.textures_delta.clear();
            results.push(result);
        }
        let mut sent = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let SessionMsg::Input { event } = m
                && !matches!(event, InputEvent::MouseMove { .. })
            {
                sent.push(event);
            }
        }
        (sent, results)
    }

    fn key_event(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    fn remote(name: &str, down: bool) -> InputEvent {
        InputEvent::Key {
            key: name.into(),
            down,
        }
    }

    #[test]
    fn tab_goes_to_the_remote_computer() {
        let none = egui::Modifiers::default();
        let tab = |pressed| key_event(egui::Key::Tab, pressed, none);
        // Several presses: egui moves its own focus on Tab; that must not swallow the next one.
        let frames = vec![
            vec![tab(true)],
            vec![tab(false)],
            vec![tab(true)],
            vec![tab(false)],
            vec![tab(true), tab(false)],
        ];
        assert_eq!(
            keys_sent_by_a_screen_window(&frames, &[]),
            vec![
                remote("Tab", true),
                remote("Tab", false),
                remote("Tab", true),
                remote("Tab", false),
                remote("Tab", true),
                remote("Tab", false)
            ]
        );
    }

    #[test]
    fn space_or_enter_after_tab_does_not_click_the_bar() {
        // egui used to move its focus to the bar's buttons on Tab (and the
        // arrows): the next Space clicked one of them (Disconnect) instead of
        // reaching the remote computer.
        let none = egui::Modifiers::default();
        let press = |k: egui::Key| vec![key_event(k, true, none), key_event(k, false, none)];
        let mut frames = vec![vec![]];
        for k in [
            egui::Key::Tab,
            egui::Key::Tab,
            egui::Key::ArrowRight,
            egui::Key::ArrowDown,
            egui::Key::Escape,
            egui::Key::Tab,
        ] {
            frames.push(press(k));
            frames.push(vec![
                egui::Event::Text(" ".into()),
                key_event(egui::Key::Space, true, none),
                key_event(egui::Key::Space, false, none),
            ]);
            frames.push(press(egui::Key::Enter));
        }
        let sent = keys_sent_by_a_screen_window(&frames, &[]);
        let mut want = Vec::new();
        for k in ["Tab", "Tab", "ArrowRight", "ArrowDown", "Escape", "Tab"] {
            want.extend([
                remote(k, true),
                remote(k, false),
                InputEvent::Text { text: " ".into() },
                remote("Enter", true),
                remote("Enter", false),
            ]);
        }
        assert_eq!(sent, want);
    }

    #[test]
    fn shift_tab_and_ctrl_tab_go_to_the_remote_computer() {
        let shift = egui::Modifiers::SHIFT;
        let ctrl = egui::Modifiers::CTRL;
        let none = egui::Modifiers::default();
        let frames = vec![
            vec![key_event(egui::Key::Tab, true, shift)],
            vec![key_event(egui::Key::Tab, false, shift)],
            vec![],
            vec![key_event(egui::Key::Tab, true, ctrl)],
            vec![key_event(egui::Key::Tab, false, ctrl)],
            vec![],
        ];
        assert_eq!(
            keys_sent_by_a_screen_window(&frames, &[shift, shift, none, ctrl, ctrl, none]),
            vec![
                remote("Shift", true),
                remote("Tab", true),
                remote("Tab", false),
                remote("Shift", false),
                remote("Control", true),
                remote("Tab", true),
                remote("Tab", false),
                remote("Control", false),
            ]
        );
    }

    #[test]
    fn tab_is_a_key_not_text() {
        assert_eq!(remote_key(egui::Key::Tab), Some(("Tab", false)));
        let mut prev = egui::Modifiers::default();
        let out = map_events(
            &[
                key_event(egui::Key::Tab, true, Default::default()),
                key_event(egui::Key::Tab, false, Default::default()),
            ],
            Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0)),
            Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0)),
            0,
            &mut prev,
            &mut false,
            Default::default(),
            true,
        );
        assert_eq!(out, vec![remote("Tab", true), remote("Tab", false)]);
    }

    #[test]
    fn hidden_controls_show_after_a_second_at_the_top_edge() {
        const H: f32 = 1000.0;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut r = Reveal::default();
        r.step(Some(300.0), H, false, at(0));
        assert!(
            !r.shown && r.wait(at(0)).is_none(),
            "nothing while the mouse is on the picture"
        );
        r.step(Some(1.0), H, false, at(100));
        assert!(!r.shown);
        assert_eq!(
            r.wait(at(600)),
            Some(Duration::from_millis(510)),
            "looks again when the second is up"
        );
        r.step(Some(2.0), H, false, at(1099));
        assert!(!r.shown, "not before a whole second");
        r.step(Some(0.0), H, false, at(1100));
        assert!(r.shown);
        assert!(r.wait(at(1100)).is_none());

        // The edge is 3 % of the window's height (30 of 1000), at least 4 points.
        let mut r = Reveal::default();
        r.step(Some(31.0), H, false, at(0));
        assert!(r.at_top_since.is_none(), "below the edge");
        r.step(Some(29.0), H, false, at(0));
        r.step(Some(29.0), H, false, at(1000));
        assert!(r.shown);
        let mut r = Reveal::default();
        r.step(Some(3.5), 50.0, false, at(0));
        assert!(r.at_top_since.is_some(), "small windows keep 4 points");
    }

    #[test]
    fn leaving_the_top_edge_restarts_the_wait() {
        const H: f32 = 1000.0;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut r = Reveal::default();
        r.step(Some(0.0), H, false, at(0));
        r.step(Some(50.0), H, false, at(900));
        r.step(Some(0.0), H, false, at(1000));
        assert!(!r.shown);
        r.step(Some(0.0), H, false, at(1500));
        assert!(!r.shown, "only 0.5 s since it came back");
        r.step(Some(300.0), H, false, at(1550));
        r.step(None, H, false, at(1600));
        r.step(Some(0.0), H, false, at(2700));
        assert!(!r.shown, "leaving the window elsewhere counts as leaving");
    }

    #[test]
    fn the_title_bar_counts_as_the_top_edge() {
        const H: f32 = 1000.0;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut r = Reveal::default();
        r.step(Some(200.0), H, false, at(0));
        r.step(Some(40.0), H, false, at(10));
        r.step(None, H, false, at(20)); // left through the top: on the title bar
        assert!(!r.shown && r.wait(at(20)).is_some());
        r.step(None, H, false, at(1020));
        assert!(r.shown, "a second on the title bar");
        r.step(None, H, false, at(3000));
        assert!(r.shown, "stays while the mouse is on the title bar");
        r.step(Some(20.0), H, false, at(3100));
        assert!(r.shown, "back onto the controls");
        r.step(Some(500.0), H, false, at(3200));
        assert!(!r.shown, "gone once the mouse is on the picture");
        r.step(None, H, false, at(3300));
        r.step(None, H, false, at(5000));
        assert!(
            !r.shown,
            "left from the middle of the picture: not the title bar"
        );
    }

    #[test]
    fn shown_controls_stay_while_used_and_go_when_the_mouse_leaves() {
        const H: f32 = 1000.0;
        let t0 = Instant::now();
        let mut r = Reveal {
            at_top_since: Some(t0),
            shown: true,
            ..Default::default()
        };
        r.step(Some(BAR_HEIGHT - 5.0), H, false, t0);
        assert!(r.shown, "mouse on the controls");
        r.step(Some(400.0), H, true, t0);
        assert!(r.shown, "a menu of the controls is open");
        r.step(Some(400.0), H, false, t0);
        assert!(!r.shown && r.at_top_since.is_none());
        r.step(None, H, false, t0);
        assert!(!r.shown);
    }

    #[test]
    fn clicks_under_shown_controls_are_not_for_the_remote() {
        let visible = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        assert_eq!(below(visible, None), visible);
        let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, BAR_HEIGHT));
        let cut = below(visible, Some(bar));
        assert_eq!(
            cut,
            Rect::from_min_max(Pos2::new(0.0, BAR_HEIGHT), Pos2::new(800.0, 600.0))
        );
        let press = egui::Event::PointerButton {
            pos: Pos2::new(400.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        };
        let mut prev = egui::Modifiers::default();
        assert!(
            map_events(
                &[press],
                visible,
                cut,
                0,
                &mut prev,
                &mut false,
                Default::default(),
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn fit_keeps_aspect() {
        let r = fit_rect(
            Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 1000.0)),
            1920.0,
            1080.0,
        );
        assert!((r.width() / r.height() - 1920.0 / 1080.0).abs() < 0.01);
        assert_eq!(r.width(), 1000.0);
        assert_eq!(r.center(), Pos2::new(500.0, 500.0));
    }

    #[test]
    fn sample_data_is_consistent() {
        let o = sample_overview();
        assert!(o.machines.iter().any(|m| m.machine.monitors.len() == 2));
        assert!(o.machines.iter().any(|m| !m.online));
    }

    #[test]
    fn a_users_sample_shows_their_computers_without_technical_details() {
        let mut o = sample_overview();
        sample_as_user(&mut o);
        assert_eq!(o.role, "user");
        assert_eq!(o.user_name, "Anna");
        let ids: Vec<&str> = o.machines.iter().map(|m| m.machine.id.as_str()).collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(ids.contains(&"demo-office") && !ids.contains(&"demo-srv"));
        for m in &o.machines {
            assert!(
                m.machine.hostname.is_empty()
                    && m.machine.version.is_empty()
                    && m.machine.tags.is_empty()
            );
            assert!(
                m.stats.is_none()
                    && m.load.is_empty()
                    && m.activity.is_none()
                    && m.disk_health.is_none()
            );
            assert!(m.user_names.is_empty() && m.added.is_none() && m.up_to_date);
            assert!(!m.machine.os.is_empty(), "the system stays: it is the icon");
        }
        assert!(
            o.users.is_empty()
                && o.tags.is_empty()
                && o.sessions.is_empty()
                && o.install_url.is_empty()
        );
        // Searching finds nothing technical any more (no addresses, no host names).
        let office = o
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-office")
            .unwrap();
        assert!(matches_search(office, "office"));
    }

    #[test]
    fn sample_tags_exist_and_are_sorted() {
        let o = sample_overview();
        for m in &o.machines {
            assert!(
                m.machine
                    .tags
                    .iter()
                    .all(|id| o.tags.iter().any(|t| t.id == *id)),
                "{} has an unknown tag",
                m.machine.name
            );
            assert_eq!(tags_of(&m.machine, &o.tags).len(), m.machine.tags.len());
        }
        let names: Vec<_> = o.tags.iter().map(|t| t.name.to_lowercase()).collect();
        assert!(names.is_sorted());
        assert!(
            o.tags
                .iter()
                .all(|t| TAG_COLORS.iter().any(|(n, _)| *n == t.color))
        );
    }

    #[test]
    fn sort_by_activity_puts_the_busiest_computers_first() {
        use crate::activity::Activity;
        let o = sample_overview();
        let mut ms: Vec<MachineView> = o.machines.clone();
        // The sample's busy one (Anna) and the reception, plus an offline
        // computer that last said it was very busy (no longer counts).
        let front = ms.iter_mut().find(|m| !m.online).unwrap();
        front.activity = Some(Activity {
            mouse: 500.0,
            keys: 5000,
        });
        let names = |ms: &[MachineView], by: bool| {
            let mut listed: Vec<&MachineView> = ms.iter().collect();
            sort_machines(&mut listed, by);
            listed
                .iter()
                .map(|m| m.machine.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&ms, false),
            [
                "Accounting server",
                "Anna's laptop",
                "Design workstation",
                "Front desk",
                "Office PC"
            ]
        );
        assert_eq!(
            names(&ms, true),
            [
                "Anna's laptop",
                "Office PC",
                "Accounting server",
                "Design workstation",
                "Front desk"
            ],
            "busiest first, then the other online ones by name, offline last"
        );
        // An online computer from an older helper (nothing known) comes after
        // the ones that said nobody is at them, still before offline ones.
        ms.iter_mut()
            .find(|m| m.machine.name == "Accounting server")
            .unwrap()
            .activity = None;
        assert_eq!(
            names(&ms, true),
            [
                "Anna's laptop",
                "Office PC",
                "Design workstation",
                "Accounting server",
                "Front desk"
            ]
        );
    }

    #[test]
    fn the_system_icon_shows_activity_only_while_online() {
        let o = sample_overview();
        let anna = o
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-anna")
            .unwrap();
        let ubuntu = o
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-ubuntu")
            .unwrap();
        let fill = activity_fill(anna).unwrap();
        assert!(fill.r() > 200 && fill.g() < 60, "busy = red: {fill:?}");
        assert_eq!(
            activity_fill(ubuntu),
            Some(Color32::from_rgb(14, 14, 16)),
            "nobody = black"
        );
        let mut offline = anna.clone();
        offline.online = false;
        assert_eq!(activity_fill(&offline), None);
    }

    #[test]
    fn sort_by_activity_is_remembered_and_off_for_older_settings() {
        let cfg: ViewerConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.sort_by_activity);
        let cfg = ViewerConfig {
            sort_by_activity: true,
            ..Default::default()
        };
        let back: ViewerConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(back.sort_by_activity);
    }

    /// Draws the details card of `mv` headless; `events` go into that frame.
    fn details_frame(
        app: &mut ViewerApp,
        ctx: &egui::Context,
        mv: &MachineView,
        events: Vec<egui::Event>,
    ) -> Vec<egui::epaint::ClippedShape> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 800.0))),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| app.machine_details(ctx, ui, mv));
        out.textures_delta.clear();
        out.shapes
    }

    /// Where a button's text is drawn in the details card, if it is.
    fn details_button(
        app: &mut ViewerApp,
        ctx: &egui::Context,
        mv: &MachineView,
        label: &str,
    ) -> Option<Pos2> {
        details_frame(app, ctx, mv, vec![])
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            })
    }

    fn click_details(app: &mut ViewerApp, ctx: &egui::Context, mv: &MachineView, label: &str) {
        let at = details_button(app, ctx, mv, label).unwrap_or_else(|| panic!("{label} shown"));
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        details_frame(app, ctx, mv, vec![egui::Event::PointerMoved(at)]);
        details_frame(app, ctx, mv, vec![button(true)]);
        details_frame(app, ctx, mv, vec![button(false)]);
    }

    #[test]
    fn the_details_card_switches_an_open_connection_between_view_only_and_control() {
        let ctx = egui::Context::default();
        let opts = ViewerOptions {
            screenshot: Some(PathBuf::from("unused.png")),
            demo: true,
            ..Default::default()
        };
        let mut app = ViewerApp::new(&ctx, opts);
        app.sessions.clear();
        let mut mv = sample_overview().machines[0].clone();
        mv.online = true;
        let view_only = |app: &ViewerApp| app.sessions[0].handle.shared.lock().unwrap().view_only;

        // Not connected: the connect buttons, no switch.
        assert!(details_button(&mut app, &ctx, &mv, "To view only").is_none());
        assert!(details_button(&mut app, &ctx, &mv, "To control").is_none());

        // Controlling: "To view only" only watches, on the same connection.
        app.connect_machine(&ctx, &mv.machine, false);
        let id = app.sessions[0].id;
        assert!(details_button(&mut app, &ctx, &mv, "To control").is_none());
        click_details(&mut app, &ctx, &mv, "To view only");
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].id, id, "no reconnecting");
        assert!(view_only(&app));

        // Watching: "To control" takes control back.
        assert!(details_button(&mut app, &ctx, &mv, "To view only").is_none());
        click_details(&mut app, &ctx, &mv, "To control");
        assert_eq!(app.sessions[0].id, id);
        assert!(!view_only(&app));
        assert!(details_button(&mut app, &ctx, &mv, "To view only").is_some());

        // A locked view-only link can't switch: no button at all.
        {
            let mut sh = app.sessions[0].handle.shared.lock().unwrap();
            sh.view_only = true;
            sh.view_locked = true;
        }
        assert!(details_button(&mut app, &ctx, &mv, "To control").is_none());
        assert!(details_button(&mut app, &ctx, &mv, "To view only").is_none());
        assert!(details_button(&mut app, &ctx, &mv, "Disconnect").is_some());
    }

    #[test]
    fn control_on_an_open_computer_raises_its_windows_instead_of_reconnecting() {
        let ctx = egui::Context::default();
        let opts = ViewerOptions {
            screenshot: Some(PathBuf::from("unused.png")),
            demo: true,
            ..Default::default()
        };
        let mut app = ViewerApp::new(&ctx, opts);
        app.sessions.clear();
        let m = sample_overview().machines[0].machine.clone();
        app.connect_machine(&ctx, &m, true);
        let first = app.sessions[0].id;
        assert!(!app.sessions[0].raise);
        // Control: the same connection, brought to the front and controlling.
        app.connect_machine(&ctx, &m, false);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].id, first);
        assert!(app.sessions[0].raise);
        assert!(!app.sessions[0].handle.shared.lock().unwrap().view_only);
        // "View only" still opens a new connection in place of the old one.
        app.connect_machine(&ctx, &m, true);
        assert_eq!(app.sessions.len(), 1);
        assert_ne!(app.sessions[0].id, first);
        // A files-only connection isn't a screen one: Control opens screens.
        app.sessions.clear();
        app.files_machine(&ctx, &m);
        let files = app.sessions[0].id;
        app.connect_machine(&ctx, &m, false);
        assert_eq!(app.sessions.len(), 1);
        assert_ne!(app.sessions[0].id, files);
        assert!(!app.sessions[0].files_only);
    }

    /// An app with no settings file, signed in to `server` (nothing listens there).
    fn signed_in_app(ctx: &egui::Context, server: &str) -> ViewerApp {
        let opts = ViewerOptions {
            screenshot: Some(PathBuf::from("unused.png")),
            ..Default::default()
        };
        let mut app = ViewerApp::new(ctx, opts);
        app.demo = false;
        app.sessions.clear();
        app.cfg.server_url = server.into();
        app.cfg.admin_token = Some("token-a".into());
        app
    }

    fn overview_as(name: &str, role: &str) -> Overview {
        let mut o = sample_overview();
        o.user_name = name.into();
        o.role = role.into();
        if role == "user" {
            o.access_until = o.now + 3600;
        }
        o
    }

    /// Every piece of text a frame drew.
    fn drawn_texts(out: &egui::FullOutput) -> Vec<(String, Pos2)> {
        fn walk(shape: &egui::Shape, into: &mut Vec<(String, Pos2)>) {
            match shape {
                egui::Shape::Text(t) => into.push((t.galley.text().to_string(), t.pos)),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, into)),
                _ => {}
            }
        }
        let mut all = Vec::new();
        out.shapes.iter().for_each(|c| walk(&c.shape, &mut all));
        all
    }

    /// Draws the computer list and the details card for a few frames, then
    /// right-clicks just above-right of where `target` was drawn; returns
    /// the text of the frames after the click.
    fn right_click_text(
        app: &mut ViewerApp,
        ctx: &egui::Context,
        target: &str,
        offset: Vec2,
    ) -> String {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0));
        let frame = |app: &mut ViewerApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                app.machine_list(ui);
                app.central(ui);
            });
            out.textures_delta.clear();
            drawn_texts(&out)
        };
        let mut at = None;
        for _ in 0..3 {
            at = frame(app, Vec::new())
                .into_iter()
                .find(|(t, _)| t == target)
                .map(|(_, p)| p);
        }
        let at = at.unwrap_or_else(|| panic!("{target} is not drawn")) + offset;
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Default::default(),
        };
        frame(app, vec![egui::Event::PointerMoved(at)]);
        frame(app, vec![button(true)]);
        frame(app, vec![button(false)]);
        let mut seen = String::new();
        for _ in 0..3 {
            for (t, _) in frame(app, Vec::new()) {
                seen.push_str(&t);
                seen.push('\n');
            }
        }
        seen
    }

    #[test]
    fn clicking_the_computer_name_in_the_details_copies_it() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0));
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        let o = overview_as("Anna", "admin");
        let m = o.machines[0].machine.clone();
        app.overview = Some(o);
        app.selected = Some(m.id.clone());
        let frame = |app: &mut ViewerApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.central(ui));
            out.textures_delta.clear();
            out
        };
        let copied = |out: &egui::FullOutput| {
            out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            })
        };
        let mut at = None;
        for _ in 0..3 {
            let out = frame(&mut app, Vec::new());
            assert_eq!(copied(&out), None, "nothing copied before the click");
            at = drawn_texts(&out)
                .into_iter()
                .find(|(t, _)| *t == m.name)
                .map(|(_, p)| p);
        }
        let at = at.expect("the name is drawn in the details card") + Vec2::new(10.0, 10.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut app, vec![egui::Event::PointerMoved(at)]);
        frame(&mut app, vec![button(true)]);
        let out = frame(&mut app, vec![button(false)]);
        assert_eq!(copied(&out), Some(m.name.clone()));
        assert_eq!(
            app.toast.as_ref().map(|(t, _)| t.as_str()),
            Some("Name copied")
        );
    }

    #[test]
    fn a_short_list_has_no_search_box_or_count() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0));
        let texts = |o: Overview, search: &str| {
            let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
            app.overview = Some(o);
            app.search = search.into();
            let mut seen = String::new();
            for _ in 0..2 {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ui| app.machine_list(ui));
                out.textures_delta.clear();
                seen = drawn_texts(&out)
                    .into_iter()
                    .map(|(t, _)| t + "\n")
                    .collect();
            }
            (seen, app.search)
        };
        let full = sample_overview();
        assert!(full.machines.len() >= FEW_COMPUTERS);
        let (seen, _) = texts(full.clone(), "");
        assert!(
            seen.contains("Search computers") && seen.contains("ONLINE OF"),
            "{seen}"
        );

        for role in ["admin", "user"] {
            let mut few = overview_as("Anna", role);
            few.machines.truncate(FEW_COMPUTERS - 1);
            let (seen, search) = texts(few, "nothing matches this");
            assert!(
                !seen.contains("Search computers") && !seen.contains("ONLINE OF"),
                "{role}: {seen}"
            );
            assert!(
                search.is_empty(),
                "a search left from a longer list would hide computers with no box to clear it"
            );
            for m in full.machines.iter().take(FEW_COMPUTERS - 1) {
                assert!(
                    seen.contains(&m.machine.name),
                    "{role}: {} is listed",
                    m.machine.name
                );
            }
        }
    }

    #[test]
    fn the_history_card_opens_day_by_day_on_a_click() {
        use crate::activity_history::{HistoryView, sample_slots, summarize};
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 3000.0));
        let frame = |view: Option<&HistoryView>,
                     error: Option<&str>,
                     open: &mut bool,
                     all: &mut bool,
                     events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| history_card_ui(ui, view, error, open, all));
            out.textures_delta.clear();
            drawn_texts(&out)
        };
        let click = |p: Pos2| {
            vec![
                egui::Event::PointerMoved(p),
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ]
        };
        let has = |texts: &[(String, Pos2)], t: &str| texts.iter().any(|(s, _)| s.contains(t));
        let (mut open, mut all) = (false, false);

        let t = frame(None, None, &mut open, &mut all, vec![]);
        assert!(has(&t, "Loading"), "{t:?}");
        let t = frame(
            None,
            Some("The activity history can't be read right now"),
            &mut open,
            &mut all,
            vec![],
        );
        assert!(has(&t, "can't be read"), "{t:?}");
        let empty = summarize(&[], 1_796_083_200);
        let t = frame(Some(&empty), None, &mut open, &mut all, vec![]);
        assert!(has(&t, "Nothing recorded yet"), "{t:?}");

        let now = 1_796_083_200; // 2026-12-01
        let view = summarize(&sample_slots(now, 92, 60), now);
        assert!(view.days.len() > HISTORY_MONTH);
        let t = frame(Some(&view), None, &mut open, &mut all, vec![]);
        assert!(has(&t, "Quietest 2 hours"), "{t:?}");
        assert!(has(&t, "UTC+1"), "{t:?}");
        assert!(!has(&t, "2026-11-30"), "days stay closed at first");
        // A click on the average day (just above its hour labels) opens the days.
        let (_, hours) = t.iter().find(|(s, _)| s == "12").expect("hour labels");
        frame(
            Some(&view),
            None,
            &mut open,
            &mut all,
            click(*hours - Vec2::new(0.0, 12.0)),
        );
        assert!(open, "the bar opens the days");
        let t = frame(Some(&view), None, &mut open, &mut all, vec![]);
        let days = t.iter().filter(|(s, _)| s.contains(" 2026-")).count();
        assert_eq!(days, HISTORY_MONTH, "the last month first: {t:?}");
        assert!(has(&t, "Sun 2026-11-29"), "{t:?}");
        let label = format!("Show all {} days", view.days.len());
        let (_, at) = t.iter().find(|(s, _)| *s == label).expect("show all");
        frame(Some(&view), None, &mut open, &mut all, click(*at));
        assert!(all);
        let t = frame(Some(&view), None, &mut open, &mut all, vec![]);
        let days = t.iter().filter(|(s, _)| s.contains(" 2026-")).count();
        assert_eq!(days, view.days.len(), "every day kept");
        assert!(has(&t, "Only the last month"));
    }

    /// Draws the left list and the details for a frame with `events`;
    /// returns every text drawn.
    fn list_and_details(app: &mut ViewerApp, ctx: &egui::Context, events: Vec<egui::Event>) -> Vec<(String, Pos2)> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0))),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            app.machine_list(ui);
            app.central(ui);
        });
        out.textures_delta.clear();
        drawn_texts(&out)
    }

    /// Clicks the text that `pick` finds (a few frames to settle first),
    /// then returns the text of the frames after.
    fn click_text(app: &mut ViewerApp, ctx: &egui::Context, pick: impl Fn(&str) -> bool) -> Vec<String> {
        let mut at = None;
        for _ in 0..3 {
            at = list_and_details(app, ctx, vec![]).into_iter().find(|(t, _)| pick(t)).map(|(_, p)| p);
        }
        let seen: Vec<String> = list_and_details(app, ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        let at = at.unwrap_or_else(|| panic!("not drawn: {seen:?}")) + Vec2::new(4.0, 4.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        list_and_details(app, ctx, vec![egui::Event::PointerMoved(at)]);
        list_and_details(app, ctx, vec![button(true)]);
        list_and_details(app, ctx, vec![button(false)]);
        let mut seen = Vec::new();
        for _ in 0..2 {
            seen = list_and_details(app, ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        }
        seen
    }

    #[test]
    fn only_administrators_get_the_computers_and_users_tabs() {
        let ctx = egui::Context::default();
        for role in ["admin", "user"] {
            let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
            app.overview = Some(overview_as("Anna", role));
            let mut seen = Vec::new();
            for _ in 0..3 {
                seen = list_and_details(&mut app, &ctx, vec![]).into_iter().map(|(t, _)| t).collect();
            }
            let tabs = seen.iter().any(|t| t == "Computers") && seen.iter().any(|t| t.starts_with("Users"));
            if role == "admin" {
                assert!(tabs, "{seen:?}");
            } else {
                assert!(
                    !seen.iter().any(|t| t == "Computers" || t.starts_with("Users")),
                    "no tab at all for a person: {seen:?}"
                );
            }
            // The list is the computers (a person is let in here).
            assert!(seen.iter().any(|t| t == "Office PC"), "{role}: {seen:?}");
        }
        // A person never gets the Users list, even if it was left picked.
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(overview_as("Anna", "user"));
        app.list_tab = ListTab::Users;
        let mut seen = Vec::new();
        for _ in 0..2 {
            seen = list_and_details(&mut app, &ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        }
        assert_eq!(app.list_tab, ListTab::Computers);
        assert!(seen.iter().any(|t| t == "Office PC"), "{seen:?}");
    }

    #[test]
    fn claude_desktop_is_connected_from_the_settings_tab() {
        let dir = std::env::temp_dir().join(format!("farlink-settings-{}", crate::util::random_token(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(crate::claude_desktop::CONFIG_FILE);
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(overview_as("Administrator", "admin"));
        app.claude_folders = Some(vec![]);
        let has = |seen: &[String], t: &str| seen.iter().any(|s| s == t);

        // Not installed: where to get it, nothing to connect.
        let seen = click_text(&mut app, &ctx, |t| t == "Settings");
        assert_eq!(app.list_tab, ListTab::Settings);
        assert!(has(&seen, "Claude Desktop") && has(&seen, "Get Claude Desktop"), "{seen:?}");
        assert!(!has(&seen, "Connect to Claude Desktop"), "{seen:?}");
        assert!(!has(&seen, "Office PC"), "no computers here: {seen:?}");

        // Installed: the button writes Farlink into its settings.
        app.claude_folders = Some(vec![dir.clone()]);
        app.claude = None;
        assert!(!file.exists());
        click_text(&mut app, &ctx, |t| t == "Connect to Claude Desktop");
        let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(cfg["mcpServers"]["farlink"]["args"], serde_json::json!(["mcp"]));
        assert!(app.toast.as_ref().is_some_and(|(t, _)| t.starts_with("Farlink added")));

        // Connected (the test program isn't called "farlink", so name it): no button.
        std::fs::write(&file, r#"{"mcpServers":{"farlink":{"command":"farlink","args":["mcp"]}}}"#).unwrap();
        app.claude = None;
        let seen: Vec<String> = list_and_details(&mut app, &ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        assert!(has(&seen, "Connected") && !has(&seen, "Connect to Claude Desktop"), "{seen:?}");

        // A broken file is reported and left alone.
        std::fs::write(&file, "{ not json").unwrap();
        app.claude = None;
        click_text(&mut app, &ctx, |t| t == "Connect to Claude Desktop");
        assert!(app.toast.as_ref().is_some_and(|(t, _)| t.starts_with("Couldn't connect")));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);

        // The status bar has no such link any more.
        std::fs::create_dir_all(&dir).unwrap();
        app.claude = None;
        let mut out = ctx.run_ui(Default::default(), |ui| app.bottom_bar(ui));
        out.textures_delta.clear();
        assert!(!drawn_texts(&out).iter().any(|(t, _)| t.contains("Connect to Claude")));
        let _ = std::fs::remove_dir_all(&dir);

        // A person has no Settings tab, even if it was left picked.
        app.overview = Some(overview_as("Anna", "user"));
        let mut seen = Vec::new();
        for _ in 0..2 {
            seen = list_and_details(&mut app, &ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        }
        assert_eq!(app.list_tab, ListTab::Computers);
        assert!(!has(&seen, "Settings") && !has(&seen, "Claude Desktop"), "{seen:?}");
    }

    #[test]
    fn administrators_let_a_user_in_from_the_users_tab() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.demo = true;
        let mut o = overview_as("Administrator", "admin");
        let now = o.now;
        o.users.push(UserView {
            id: "u-olga".into(),
            name: "Olga".into(),
            login: "olga".into(),
            role: "user".into(),
            install_url: String::new(),
            machines: vec!["demo-office".into()],
            access_until: 0,
            access_asked: now - 300,
        });
        o.users.push(UserView {
            id: "u-boss".into(),
            name: "Boss".into(),
            login: "boss".into(),
            role: "admin".into(),
            install_url: String::new(),
            machines: vec![],
            access_until: 0,
            access_asked: 0,
        });
        app.overview = Some(o);

        // The tab says someone is asking; it lists people only, the asking one first and picked.
        let seen = click_text(&mut app, &ctx, |t| t == "Users · 1 asking");
        assert_eq!(app.list_tab, ListTab::Users);
        assert!(!seen.iter().any(|t| t == "Boss"), "administrators always have access: {seen:?}");
        let olga = seen.iter().position(|t| t == "Olga").expect("Olga listed");
        let anna = seen.iter().position(|t| t == "Anna").expect("Anna listed");
        assert!(olga < anna, "asking first: {seen:?}");
        assert_eq!(app.selected_user.as_deref(), Some("u-olga"));
        assert!(seen.iter().any(|t| t.starts_with("Asking for access since")), "{seen:?}");
        assert!(seen.iter().any(|t| t == "Their computers"), "{seen:?}");
        assert!(seen.iter().any(|t| t == "Office PC"), "{seen:?}");
        for h in ["1 h", "3 h", "6 h", "12 h", "Turn the request down"] {
            assert!(seen.iter().any(|t| t == h), "{h}: {seen:?}");
        }
        assert!(!seen.iter().any(|t| t == "Take access away"), "{seen:?}");

        // 12 hours (the default, green) from now.
        let seen = click_text(&mut app, &ctx, |t| t == "12 h");
        let u = app.overview.as_ref().unwrap().users.iter().find(|u| u.id == "u-olga").unwrap().clone();
        assert_eq!((u.access_until, u.access_asked), (now + 12 * 3600, 0));
        assert!(seen.iter().any(|t| t.starts_with("Can use their computers until") && t.ends_with("12 h left")), "{seen:?}");
        assert!(seen.iter().any(|t| t == "Users"), "nobody asking now: {seen:?}");

        // Taken away again.
        click_text(&mut app, &ctx, |t| t == "Take access away");
        let u = app.overview.as_ref().unwrap().users.iter().find(|u| u.id == "u-olga").unwrap().clone();
        assert_eq!(u.access_until, 0);

        // Another user is picked with a click; back to the computers.
        click_text(&mut app, &ctx, |t| t == "Anna");
        assert_eq!(app.selected_user.as_deref(), Some("demo-user-anna"));
        let seen = click_text(&mut app, &ctx, |t| t == "Computers");
        assert_eq!(app.list_tab, ListTab::Computers);
        assert!(seen.iter().any(|t| t == "Office PC"), "{seen:?}");
    }

    #[test]
    fn people_without_access_see_no_computers_and_ask_for_it() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.demo = true;
        let mut o = overview_as("Anna", "user");
        o.access_until = 0;
        let names: Vec<String> = o.machines.iter().map(|m| m.machine.name.clone()).collect();
        let now = o.now;
        app.overview = Some(o);
        let seen = click_text(&mut app, &ctx, |t| t == "Ask for access");
        for n in &names {
            assert!(!seen.contains(n), "{n} must not be listed: {seen:?}");
        }
        assert!(seen.iter().any(|t| t == "No access right now"), "{seen:?}");
        assert!(seen.iter().any(|t| t == "Ask an administrator for access (on the left)"), "{seen:?}");
        assert_eq!(app.overview.as_ref().unwrap().access_asked, now);
        assert!(seen.iter().any(|t| t.starts_with("You asked at")), "{seen:?}");
        assert!(!seen.iter().any(|t| t == "Ask for access"), "asked once: {seen:?}");

        // An administrator let her in: her computers, and until when.
        let o = app.overview.as_mut().unwrap();
        o.access_until = now + 3 * 3600;
        o.access_asked = 0;
        let mut seen = Vec::new();
        for _ in 0..2 {
            seen = list_and_details(&mut app, &ctx, vec![]).into_iter().map(|(t, _)| t).collect();
        }
        assert!(seen.iter().any(|t| t.starts_with("You can use your computers until") && t.ends_with("(3 h left)")), "{seen:?}");
        assert!(seen.iter().any(|t| t == "Office PC"), "{seen:?}");
    }

    #[test]
    fn access_is_put_in_words() {
        assert_eq!(time_left(45 * 60), "45 min");
        assert_eq!(time_left(45 * 60 - 10), "45 min", "rounded up");
        assert_eq!(time_left(3 * 3600), "3 h");
        assert_eq!(time_left(3 * 3600 + 20 * 60), "3 h 20 min");
        assert_eq!(clock_at(0).len(), 5);
        let mut u = UserView {
            id: "u".into(),
            name: "U".into(),
            login: "u".into(),
            role: "user".into(),
            install_url: String::new(),
            machines: vec![],
            access_until: 0,
            access_asked: 0,
        };
        assert_eq!(access_line(&u, 100), ("No access now".to_string(), MUTED));
        u.access_asked = 50;
        assert_eq!(access_line(&u, 100).1, AMBER);
        assert!(is_asking(&u));
        u.access_until = 100 + 3600;
        let (text, color) = access_line(&u, 100);
        assert!(text.ends_with("1 h left") && color == OK, "{text}");
        assert!(!access_line(&u, 100 + 3600).0.contains("until"), "over at the end");
    }

    #[test]
    fn people_can_wake_computers_from_the_list() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        let mut o = overview_as("Anna", "user");
        let asleep = o
            .machines
            .iter()
            .find(|m| m.can_wake)
            .expect("a sleeping sample computer")
            .machine
            .name
            .clone();
        app.overview = Some(o.clone());
        let seen = right_click_text(&mut app, &ctx, &asleep, Vec2::new(10.0, 5.0));
        assert!(seen.contains("Wake up"), "{seen}");
        assert!(
            !seen.contains("Rename"),
            "renaming stays with administrators: {seen}"
        );

        // Administrators get it too, next to their own items.
        o.role = "admin".into();
        app.overview = Some(o);
        let seen = right_click_text(&mut app, &ctx, &asleep, Vec2::new(10.0, 5.0));
        assert!(
            seen.contains("Wake up") && seen.contains("Rename"),
            "{seen}"
        );
    }

    #[test]
    fn only_administrators_get_the_screen_preview_menu() {
        let ctx = egui::Context::default();
        for role in ["user", "admin"] {
            let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
            let o = overview_as("Anna", role);
            let mon = o
                .machines
                .iter()
                .find(|m| m.machine.id == "demo-anna")
                .unwrap()
                .machine
                .monitors[0]
                .clone();
            app.overview = Some(o);
            app.selected = Some("demo-anna".into());
            // People see "Screen 1", administrators the monitor's name and size.
            let target = if role == "user" {
                "Screen 1 · main".to_string()
            } else {
                format!("{} · main", mon.label())
            };
            // Above the screen's name, inside its picture.
            let seen = right_click_text(&mut app, &ctx, &target, Vec2::new(20.0, -30.0));
            let menu = seen.contains("Take screenshot") && seen.contains("Forget window position");
            assert_eq!(menu, role == "admin", "{role}: {seen}");
        }
    }

    #[test]
    fn accounts_are_added_switched_and_signed_out() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(overview_as("Administrator", "admin"));
        app.selected = Some("demo-office".into());
        app.tag_filter.insert("t1".into(), TagPick::With);
        app.search = "office".into();

        // "Add account": the administrator is kept, the sign-in card comes with the same server.
        app.add_account();
        assert!(!app.signed_in());
        assert!(
            app.overview.is_none()
                && app.selected.is_none()
                && app.tag_filter.is_empty()
                && app.search.is_empty()
        );
        assert_eq!(app.server_input, "http://127.0.0.1:9");
        assert_eq!(app.cfg.accounts.len(), 1);
        assert_eq!(app.cfg.accounts[0].label(), "Administrator · 127.0.0.1:9");
        assert!(app.cfg.accounts[0].admin);

        // A person signs in on another server (what the login job's answer does).
        app.cfg.server_url = "http://127.0.0.1:7".into();
        app.cfg.user_name = "anna".into();
        app.cfg.admin_token = Some("token-b".into());
        app.cfg.signed_in_now();
        app.overview = Some(overview_as("Anna", "user"));
        app.selected = Some("demo-office".into());

        // Back to the administrator: Anna stays one click away.
        app.switch_account(&ctx, 0);
        assert!(app.signed_in());
        assert_eq!(app.cfg.server_url, "http://127.0.0.1:9");
        assert_eq!(app.cfg.admin_token.as_deref(), Some("token-a"));
        assert_eq!(app.cfg.user_name, "");
        assert!(
            app.overview.is_none(),
            "nothing of Anna's list is shown for the administrator"
        );
        assert!(app.selected.is_none());
        assert!(
            app.job_overview.is_some(),
            "the administrator's list is asked for at once"
        );
        assert_eq!(app.cfg.accounts.len(), 1);
        assert_eq!(app.cfg.accounts[0].label(), "Anna · 127.0.0.1:7");
        assert!(!app.cfg.accounts[0].admin);

        // A wrong number changes nothing.
        app.switch_account(&ctx, 5);
        assert_eq!(app.cfg.admin_token.as_deref(), Some("token-a"));

        // Sign out ends only the account in use.
        app.sign_out();
        assert!(!app.signed_in());
        assert_eq!(app.cfg.accounts.len(), 1);
        app.switch_account(&ctx, 0);
        assert_eq!(app.cfg.admin_token.as_deref(), Some("token-b"));
        assert!(
            app.cfg.accounts.is_empty(),
            "the signed-out administrator is not remembered"
        );
    }

    #[test]
    fn switching_from_the_demo_leaves_it() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.cfg.set_current_aside("Administrator", true);
        app.demo = true;
        app.overview = Some(sample_overview());
        app.switch_account(&ctx, 0);
        assert!(!app.demo);
        assert!(app.signed_in());
        assert!(app.overview.is_none());
        assert!(app.cfg.accounts.is_empty(), "the demo is not an account");
    }

    #[test]
    fn account_menu_and_sign_in_card_draw() {
        let ctx = egui::Context::default();
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(overview_as("Administrator", "admin"));
        app.add_account();
        // Signed out with a remembered account: the menu and the card's list are shown.
        for _ in 0..2 {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                app.bottom_bar(ui);
                app.central(ui);
            });
            out.textures_delta.clear();
        }
        app.switch_account(&ctx, 0);
        let mut out = ctx.run_ui(Default::default(), |ui| app.bottom_bar(ui));
        out.textures_delta.clear();
        assert!(app.signed_in());
    }

    #[test]
    fn the_tag_filter_shows_computers_with_every_picked_tag() {
        let o = sample_overview();
        let shown = |filter: &[&str]| -> Vec<String> {
            let f: HashMap<String, TagPick> = filter
                .iter()
                .map(|t| (t.to_string(), TagPick::With))
                .collect();
            o.machines
                .iter()
                .filter(|m| matches_tags(m, &f))
                .map(|m| m.machine.id.clone())
                .collect()
        };
        assert_eq!(shown(&[]).len(), o.machines.len(), "nothing picked: all");
        assert_eq!(shown(&["demo-tag-wol"]), ["demo-office", "demo-front"]);
        assert_eq!(
            shown(&["demo-tag-wol", "demo-tag-office"]),
            ["demo-office", "demo-front"]
        );
        assert_eq!(
            shown(&["demo-tag-wol", "demo-tag-servers"]),
            Vec::<String>::new(),
            "all picked tags, not any"
        );
    }

    #[test]
    fn a_tag_picked_without_hides_the_computers_that_have_it() {
        let o = sample_overview();
        let shown = |filter: &[(&str, TagPick)]| -> Vec<String> {
            let f: HashMap<String, TagPick> =
                filter.iter().map(|(t, p)| (t.to_string(), *p)).collect();
            o.machines
                .iter()
                .filter(|m| matches_tags(m, &f))
                .map(|m| m.machine.id.clone())
                .collect()
        };
        let all: Vec<String> = o.machines.iter().map(|m| m.machine.id.clone()).collect();
        let without_wol = shown(&[("demo-tag-wol", TagPick::Without)]);
        assert_eq!(
            without_wol,
            all.iter()
                .filter(|id| *id != "demo-office" && *id != "demo-front")
                .cloned()
                .collect::<Vec<_>>()
        );
        assert!(without_wol.contains(&"demo-srv".to_string()));
        assert!(
            without_wol.iter().any(|id| o
                .machines
                .iter()
                .any(|m| &m.machine.id == id && m.machine.tags.is_empty())),
            "computers with no tags at all stay"
        );
        // With and without together: office computers that are not servers.
        assert_eq!(
            shown(&[
                ("demo-tag-office", TagPick::With),
                ("demo-tag-servers", TagPick::Without)
            ]),
            ["demo-office", "demo-front"]
        );
        assert_eq!(
            shown(&[
                ("demo-tag-office", TagPick::With),
                ("demo-tag-wol", TagPick::Without)
            ]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_ups_not_answering_stays_in_the_list_under_warnings() {
        let mut o = sample_overview();
        let m = o
            .machines
            .iter_mut()
            .find(|m| m.ups.is_none() && !has_warning(m))
            .expect("a computer with no UPS and no warning");
        let good = crate::ups::demo_ups();
        let quiet = crate::ups::nut::not_answering(Some(&good), "cyberpower", "");
        let mut store = crate::ups::UpsStore::default();
        store.record("x", vec![good.clone()], 1000);
        store.record("x", vec![quiet.clone()], 1015);
        m.ups = store.report("x", 1015);
        assert!(has_ups(m), "still shown, not hidden");
        assert!(has_warning(m), "under the Warnings chip");
        let u = m.ups.as_ref().unwrap().main().unwrap();
        assert_eq!(disk_level_color(u.shown_level()), AMBER);
        assert_eq!(u.verdict(), "not answering");
        assert_eq!(battery_fill(&quiet), 0.0, "outline only: no charge known");
        assert_eq!(battery_fill(&good), 1.0);
        assert_eq!(
            battery_fill(&crate::ups::Ups {
                charge: Some(40),
                ..good
            }),
            0.4
        );
    }

    #[test]
    fn the_warnings_and_ups_chips_filter_both_ways() {
        let mut o = sample_overview();
        let shown = |o: &Overview, f: StateFilter| -> Vec<String> {
            o.machines
                .iter()
                .filter(|m| f.matches(m))
                .map(|m| m.machine.id.clone())
                .collect()
        };
        let all: Vec<String> = o.machines.iter().map(|m| m.machine.id.clone()).collect();
        assert_eq!(
            shown(&o, StateFilter::default()),
            all,
            "nothing picked: all"
        );

        let with = |w, u| StateFilter {
            warnings: w,
            ups: u,
            ..Default::default()
        };
        let ups = shown(&o, with(None, Some(TagPick::With)));
        assert_eq!(ups, ["demo-office", "demo-srv", "demo-anna"]);
        let no_ups = shown(&o, with(None, Some(TagPick::Without)));
        assert_eq!(
            ups.len() + no_ups.len(),
            all.len(),
            "right-click shows exactly the others"
        );
        assert!(no_ups.iter().all(|id| !ups.contains(id)));

        let warned = shown(&o, with(Some(TagPick::With), None));
        assert!(
            warned.contains(&"demo-srv".to_string()),
            "out of date, worn disk and UPS: {warned:?}"
        );
        assert!(!warned.contains(&"demo-ubuntu".to_string()), "{warned:?}");
        let calm = shown(&o, with(Some(TagPick::Without), None));
        assert_eq!(warned.len() + calm.len(), all.len());
        assert!(calm.iter().all(|id| !warned.contains(id)));

        // Both at once: computers with a UPS and nothing to look at.
        let both = shown(&o, with(Some(TagPick::Without), Some(TagPick::With)));
        assert!(both.iter().all(|id| ups.contains(id) && calm.contains(id)));
        assert!(!both.contains(&"demo-srv".to_string()));

        // Each mark alone makes a warning.
        let id = "demo-ubuntu";
        let base = o.machines.iter().position(|m| m.machine.id == id).unwrap();
        let srv = o
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-srv")
            .unwrap()
            .clone();
        assert!(!has_warning(&o.machines[base]) && !has_ups(&o.machines[base]));
        o.machines[base].up_to_date = false;
        assert!(has_warning(&o.machines[base]), "an out-of-date host");
        o.machines[base].up_to_date = true;
        o.machines[base].update_error = Some("failed".into());
        assert!(has_warning(&o.machines[base]), "a failed update");
        o.machines[base].update_error = None;
        o.machines[base].disk_health = srv.disk_health.clone();
        assert!(has_warning(&o.machines[base]), "a disk to watch");
        o.machines[base].disk_health = None;
        o.machines[base].ups = srv.ups.clone();
        assert!(
            has_warning(&o.machines[base]) && has_ups(&o.machines[base]),
            "a worn UPS"
        );
        let mut fine = srv.ups.clone().unwrap();
        fine.level = crate::disk_health::Level::Ok;
        for u in &mut fine.units {
            u.level = crate::disk_health::Level::Ok;
        }
        o.machines[base].ups = Some(fine.clone());
        assert!(
            !has_warning(&o.machines[base]) && has_ups(&o.machines[base]),
            "a healthy UPS"
        );
        fine.units[0].warning = Some("shuts down at 10%".into());
        o.machines[base].ups = Some(fine.clone());
        assert!(
            has_warning(&o.machines[base]),
            "a healthy UPS the computer runs down too far"
        );
        fine.units.clear();
        o.machines[base].ups = Some(fine);
        assert!(!has_ups(&o.machines[base]), "a report naming no UPS");
    }

    #[test]
    fn computers_in_use_show_who_and_can_be_filtered() {
        let o = sample_overview();
        let by = sessions_by_machine(&o);
        let srv = &by["demo-srv"];
        assert_eq!(srv.len(), 1);
        assert_eq!(
            in_use_pill(srv).map(|p| p.0).as_deref(),
            Some("MCP · controlled")
        );
        assert_eq!(
            session_line(&srv[0], o.now),
            "Artem controls it through MCP (AI assistant) · for 4 min"
        );
        let anna = &by["demo-anna"];
        assert_eq!(in_use_pill(anna).map(|p| p.0).as_deref(), Some("watched"));
        assert!(session_line(&anna[0], o.now).starts_with("Administrator watches it ·"));
        assert_eq!(in_use_pill(&[]), None);
        // One person controls, an assistant watches: controlled, MCP named.
        let mut both = anna.clone();
        both.push(SessionView {
            view_only: false,
            mcp: false,
            ..srv[0].clone()
        });
        both[0].mcp = true;
        assert_eq!(
            in_use_pill(&both).map(|p| p.0).as_deref(),
            Some("MCP · controlled")
        );

        let shown = |pick| -> Vec<String> {
            let f = StateFilter {
                in_use: Some(pick),
                ..Default::default()
            };
            o.machines
                .iter()
                .filter(|m| f.matches(m))
                .map(|m| m.machine.id.clone())
                .collect()
        };
        let busy = shown(TagPick::With);
        assert_eq!(busy.len(), 2, "{busy:?}");
        assert!(busy.iter().all(|id| by.contains_key(id)));
        assert_eq!(busy.len() + shown(TagPick::Without).len(), o.machines.len());
    }

    #[test]
    fn clicks_on_the_warnings_and_ups_chips_switch_and_take_them_off() {
        let mut p = None;
        pick_state(&mut p, TagPick::With);
        assert_eq!(p, Some(TagPick::With));
        pick_state(&mut p, TagPick::Without);
        assert_eq!(p, Some(TagPick::Without), "right-click switches it");
        pick_state(&mut p, TagPick::Without);
        assert_eq!(p, None, "the same click again takes it off");
        assert!(StateFilter::default().is_empty());
        assert!(
            !StateFilter {
                ups: Some(TagPick::Without),
                ..Default::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn right_clicking_ups_above_the_list_shows_computers_without_one() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0));
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(sample_overview());
        let frame = |app: &mut ViewerApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.machine_list(ui));
            out.textures_delta.clear();
            drawn_texts(&out)
        };
        let click = |app: &mut ViewerApp, chip: &str, button: egui::PointerButton| {
            let mut at = None;
            for _ in 0..3 {
                at = frame(app, Vec::new())
                    .into_iter()
                    .find(|(t, _)| t.trim() == chip)
                    .map(|(_, p)| p);
            }
            let at = at.unwrap_or_else(|| panic!("the {chip} chip is drawn")) + Vec2::new(4.0, 6.0);
            let ev = |pressed| egui::Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers: Default::default(),
            };
            frame(app, vec![egui::Event::PointerMoved(at)]);
            frame(app, vec![ev(true)]);
            frame(app, vec![ev(false)]);
        };
        let listed = |app: &mut ViewerApp| {
            let mut texts = String::new();
            for _ in 0..3 {
                texts = frame(app, Vec::new())
                    .into_iter()
                    .map(|(t, _)| t + "\n")
                    .collect();
            }
            texts
        };
        let o = sample_overview();
        let name = |id: &str| {
            o.machines
                .iter()
                .find(|m| m.machine.id == id)
                .unwrap()
                .machine
                .name
                .clone()
        };
        let (srv, ubuntu) = (name("demo-srv"), name("demo-ubuntu"));
        let all = listed(&mut app);
        assert!(all.contains(&srv) && all.contains(&ubuntu), "{all}");

        click(&mut app, "UPS", egui::PointerButton::Secondary);
        assert_eq!(app.state_filter.ups, Some(TagPick::Without));
        let texts = listed(&mut app);
        assert!(!texts.contains(&srv) && texts.contains(&ubuntu), "{texts}");

        click(&mut app, "UPS", egui::PointerButton::Primary);
        assert_eq!(app.state_filter.ups, Some(TagPick::With));
        let texts = listed(&mut app);
        assert!(texts.contains(&srv) && !texts.contains(&ubuntu), "{texts}");

        click(&mut app, "Warnings", egui::PointerButton::Primary);
        assert_eq!(
            app.state_filter,
            StateFilter {
                warnings: Some(TagPick::With),
                ups: Some(TagPick::With),
                ..Default::default()
            }
        );
        let texts = listed(&mut app);
        assert!(texts.contains(&srv), "a UPS and warnings: {texts}");

        click(&mut app, "Warnings", egui::PointerButton::Primary);
        click(&mut app, "UPS", egui::PointerButton::Primary);
        assert!(app.state_filter.is_empty(), "clicked again: off");
        let texts = listed(&mut app);
        assert!(texts.contains(&srv) && texts.contains(&ubuntu), "{texts}");
    }

    #[test]
    fn clicks_on_a_tag_pick_switch_and_take_it_off() {
        let mut f = HashMap::new();
        pick_tag(&mut f, "t", TagPick::With);
        assert_eq!(f.get("t"), Some(&TagPick::With));
        pick_tag(&mut f, "t", TagPick::Without);
        assert_eq!(
            f.get("t"),
            Some(&TagPick::Without),
            "right-click switches it to without"
        );
        pick_tag(&mut f, "t", TagPick::With);
        assert_eq!(
            f.get("t"),
            Some(&TagPick::With),
            "click switches it back to with"
        );
        pick_tag(&mut f, "t", TagPick::With);
        assert!(f.is_empty(), "the same click again takes it off");
        pick_tag(&mut f, "t", TagPick::Without);
        pick_tag(&mut f, "t", TagPick::Without);
        assert!(f.is_empty());
    }

    #[test]
    fn right_clicking_a_tag_above_the_list_hides_its_computers() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1500.0, 1000.0));
        let mut app = signed_in_app(&ctx, "http://127.0.0.1:9");
        app.overview = Some(sample_overview());
        let frame = |app: &mut ViewerApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.machine_list(ui));
            out.textures_delta.clear();
            drawn_texts(&out)
        };
        let click = |app: &mut ViewerApp, button: egui::PointerButton| {
            let mut at = None;
            for _ in 0..3 {
                at = frame(app, Vec::new())
                    .into_iter()
                    .find(|(t, _)| t.trim() == "Servers")
                    .map(|(_, p)| p);
            }
            let at = at.expect("the Servers tag is drawn") + Vec2::new(4.0, 6.0);
            let ev = |pressed| egui::Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers: Default::default(),
            };
            frame(app, vec![egui::Event::PointerMoved(at)]);
            frame(app, vec![ev(true)]);
            frame(app, vec![ev(false)]);
        };
        let listed = |app: &mut ViewerApp| {
            let mut texts = String::new();
            for _ in 0..3 {
                texts = frame(app, Vec::new())
                    .into_iter()
                    .map(|(t, _)| t + "\n")
                    .collect();
            }
            texts
        };
        let srv_name = sample_overview()
            .machines
            .iter()
            .find(|m| m.machine.id == "demo-srv")
            .unwrap()
            .machine
            .name
            .clone();
        assert!(listed(&mut app).contains(&srv_name), "{}", listed(&mut app));

        click(&mut app, egui::PointerButton::Secondary);
        assert_eq!(
            app.tag_filter.get("demo-tag-servers"),
            Some(&TagPick::Without)
        );
        assert!(
            !listed(&mut app).contains(&srv_name),
            "the server is hidden"
        );

        click(&mut app, egui::PointerButton::Primary);
        assert_eq!(app.tag_filter.get("demo-tag-servers"), Some(&TagPick::With));
        assert!(listed(&mut app).contains(&srv_name), "{}", listed(&mut app));

        click(&mut app, egui::PointerButton::Primary);
        assert!(app.tag_filter.is_empty(), "clicked again: off");
    }

    #[test]
    fn tag_changes_show_in_the_list_at_once() {
        let mut o = sample_overview();
        let tags = |o: &Overview, id: &str| {
            o.machines
                .iter()
                .find(|m| m.machine.id == id)
                .unwrap()
                .machine
                .tags
                .clone()
        };
        apply_tag_op(
            &mut o,
            &TagOp::Set {
                machine: "demo-anna".into(),
                tags: vec!["demo-tag-wol".into()],
            },
            "",
        );
        assert_eq!(tags(&o, "demo-anna"), ["demo-tag-wol"]);
        let op = TagOp::Create {
            name: "Accounting".into(),
            color: "amber".into(),
            put_on: Some("demo-anna".into()),
        };
        apply_tag_op(&mut o, &op, "new");
        assert_eq!(o.tags[0].name, "Accounting", "kept sorted");
        assert_eq!(tags(&o, "demo-anna"), ["demo-tag-wol", "new"]);
        apply_tag_op(
            &mut o,
            &TagOp::Edit {
                id: "new".into(),
                name: "Zebra".into(),
                color: "pink".into(),
            },
            "",
        );
        assert_eq!(
            (
                o.tags.last().unwrap().name.as_str(),
                o.tags.last().unwrap().color.as_str()
            ),
            ("Zebra", "pink")
        );
        apply_tag_op(
            &mut o,
            &TagOp::Delete {
                id: "demo-tag-wol".into(),
            },
            "",
        );
        assert!(o.tags.iter().all(|t| t.id != "demo-tag-wol"));
        assert!(
            o.machines
                .iter()
                .all(|m| !m.machine.tags.contains(&"demo-tag-wol".to_string())),
            "gone from every computer"
        );
        assert_eq!(tags(&o, "demo-anna"), ["new"]);
    }

    #[test]
    fn tag_text_stays_readable() {
        let amber = tag_color(&Tag {
            id: String::new(),
            name: String::new(),
            color: "amber".into(),
        });
        let blue = tag_color(&Tag {
            id: String::new(),
            name: String::new(),
            color: "indigo".into(),
        });
        assert_eq!(
            text_on(amber),
            Color32::from_rgb(20, 20, 24),
            "dark on amber"
        );
        assert_eq!(text_on(blue), Color32::WHITE);
    }

    #[test]
    fn shell_input_remembers_commands_only_in_the_window() {
        let mut v = ShellView::new(1);
        assert_eq!(v.title(), "Shell");
        assert_eq!(ShellView::new(3).title(), "Shell 3");
        v.input = "   ".into();
        assert_eq!(v.submit(), None, "blank lines run nothing");
        for c in ["ls", "uptime", "uptime", "df -h"] {
            v.input = c.into();
            assert_eq!(v.submit().as_deref(), Some(c));
        }
        assert_eq!(
            v.history,
            vec!["ls", "uptime", "df -h"],
            "a repeat is kept once"
        );
        assert!(v.input.is_empty());

        v.input = "half typed".into();
        v.older();
        assert_eq!(v.input, "df -h");
        v.older();
        v.older();
        v.older(); // stops at the first
        assert_eq!(v.input, "ls");
        v.newer();
        assert_eq!(v.input, "uptime");
        v.newer();
        v.newer();
        assert_eq!(v.input, "half typed", "back to what was being typed");
        v.newer();
        assert_eq!(v.input, "half typed");

        // Running an older command puts it last again.
        v.older();
        v.older();
        assert_eq!(v.submit().as_deref(), Some("uptime"));
        assert_eq!(v.history.last().map(String::as_str), Some("uptime"));
    }

    #[test]
    fn shell_history_is_bounded_and_never_part_of_the_settings() {
        let mut v = ShellView::new(1);
        for i in 0..SHELL_HISTORY + 20 {
            v.input = format!("echo {i}");
            v.submit();
        }
        assert_eq!(v.history.len(), SHELL_HISTORY);
        assert_eq!(v.history[0], "echo 20");
        let saved = serde_json::to_string(&ViewerConfig::default()).unwrap();
        assert!(
            !saved.contains("shell"),
            "nothing about shells is saved: {saved}"
        );
    }

    /// A shell window drawn headless, on the demo session (its shell is this
    /// computer's: Unix only, as the commands are).
    #[cfg(unix)]
    struct ShellHarness {
        ctx: egui::Context,
        view: ShellView,
        handle: SessionHandle,
        /// Frames run on a real clock (scrolling is animated).
        start: Instant,
    }

    #[cfg(unix)]
    const SHELL_SIZE: Vec2 = Vec2::new(600.0, 300.0);

    #[cfg(unix)]
    impl ShellHarness {
        fn new() -> Self {
            let handle = SessionHandle::start(
                crate::net::Target::Demo,
                Quality::default(),
                false,
                Arc::new(|| {}),
            );
            ShellHarness {
                ctx: egui::Context::default(),
                view: ShellView::new(1),
                handle,
                start: Instant::now(),
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<egui::epaint::ClippedShape> {
            let time = Some(self.start.elapsed().as_secs_f64());
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SHELL_SIZE)),
                time,
                events,
                ..Default::default()
            };
            let mut out = self
                .ctx
                .run_ui(raw, |ui| shell_ui(ui, &mut self.view, &self.handle, 7));
            out.textures_delta.clear();
            out.shapes
        }

        /// Draws frames until `done` says so (the demo shell answers on its own thread).
        fn wait(&mut self, what: &str, done: impl Fn(&crate::net::ShellLog) -> bool) {
            let until = Instant::now() + Duration::from_secs(15);
            while !done(&self.handle.shared.lock().unwrap().shell) {
                assert!(
                    Instant::now() < until,
                    "waited too long for {what}: {:?}",
                    self.handle.shared.lock().unwrap().shell.text()
                );
                self.frame(vec![]);
                std::thread::sleep(Duration::from_millis(10));
            }
            self.frame(vec![]);
        }

        /// Lets animations (scrolling) finish.
        fn settle(&mut self) {
            let until = Instant::now() + Duration::from_millis(500);
            while Instant::now() < until {
                self.frame(vec![]);
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn ready(mut self) -> Self {
            self.wait("the shell", |l| l.cwd.is_some() && l.running.is_none());
            self
        }

        fn focused(&self) -> bool {
            self.ctx
                .memory(|m| m.has_focus(egui::Id::unique(("farlink-shell-input", 7u64))))
        }

        /// Types a line and presses Enter.
        fn enter(&mut self, line: &str) {
            self.frame(vec![egui::Event::Text(line.into())]);
            self.frame(vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]);
        }

        /// Where the transcript ends on screen (its text is one galley).
        fn transcript_bottom(&mut self) -> f32 {
            let shapes = self.frame(vec![]);
            shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::Shape::Text(t) if t.galley.text().contains("line 0\n") => {
                        Some(t.pos.y + t.galley.size().y)
                    }
                    _ => None,
                })
                .expect("transcript drawn")
        }
    }

    #[cfg(unix)]
    #[test]
    fn shell_input_takes_the_keyboard_once_the_shell_answers() {
        let mut h = ShellHarness::new();
        h.frame(vec![]);
        let h = h.ready();
        assert!(
            h.focused(),
            "the command line has the keyboard as soon as it can be used"
        );
    }

    #[cfg(unix)]
    #[test]
    fn enter_runs_every_command() {
        let mut h = ShellHarness::new().ready();
        h.enter("echo first-$((40+2))");
        assert!(h.view.input.is_empty(), "the line is emptied");
        h.wait("the first command", |l| {
            l.running.is_none() && l.text().contains("first-42\n")
        });
        assert!(h.focused(), "the line keeps the keyboard after Enter");
        // The second Enter used to do nothing.
        h.enter("echo second-$((40+3))");
        h.wait("the second command", |l| {
            l.running.is_none() && l.text().contains("second-43\n")
        });
        let text = h.handle.shared.lock().unwrap().shell.text();
        assert!(
            text.find("first-42").unwrap() < text.find("second-43").unwrap(),
            "output is added below: {text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn full_screen_programs_are_explained_not_started() {
        let mut h = ShellHarness::new().ready();
        h.enter("htop");
        h.frame(vec![]);
        {
            let sh = h.handle.shared.lock().unwrap();
            assert_eq!(sh.shell.running, None, "htop was not started");
            assert!(
                sh.shell.text().contains("[htop needs a full terminal"),
                "{}",
                sh.shell.text()
            );
        }
        h.enter("echo next-$((1+1))");
        h.wait("the next command", |l| {
            l.running.is_none() && l.text().contains("next-2\n")
        });
    }

    #[cfg(unix)]
    #[test]
    fn enter_shows_the_end_of_the_transcript() {
        let mut h = ShellHarness::new().ready();
        {
            let mut sh = h.handle.shared.lock().unwrap();
            for i in 0..200 {
                sh.shell
                    .push(crate::net::ShellText::Out, &format!("line {i}\n"));
            }
        }
        h.settle();
        assert!(h.transcript_bottom() < SHELL_SIZE.y, "starts at the end");
        // Scroll up to read earlier lines: new output must not pull the view away.
        for _ in 0..5 {
            h.frame(vec![
                egui::Event::PointerMoved(Pos2::new(300.0, 100.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Page,
                    delta: Vec2::new(0.0, 1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        h.settle();
        let up = h.transcript_bottom();
        assert!(
            up > SHELL_SIZE.y * 3.0,
            "scrolled up: transcript ends at {up}"
        );
        h.handle
            .shared
            .lock()
            .unwrap()
            .shell
            .push(crate::net::ShellText::Out, "more\n");
        h.settle();
        assert!(
            h.transcript_bottom() > SHELL_SIZE.y * 3.0,
            "output arriving keeps the place"
        );
        // Enter goes to the end, and the command's output stays in view.
        h.enter("echo after-enter");
        h.wait("the command", |l| {
            l.running.is_none() && l.text().contains("after-enter\n")
        });
        h.settle();
        let end = h.transcript_bottom();
        assert!(
            end < SHELL_SIZE.y,
            "Enter shows the end: transcript ends at {end}"
        );
    }

    #[test]
    fn administrators_record_every_screen_each_to_its_own_mp4_in_the_temporary_folder() {
        // Connected to nothing: only the pictures this test puts in.
        let (handle, _rx) = SessionHandle::recording(true);
        let mut s = OpenSession::new(
            1,
            handle,
            Some("m1".into()),
            "PC".into(),
            Quality::default(),
            &ViewerConfig::default(),
        );
        let mon = MonitorInfo {
            index: 0,
            name: "Screen 1".into(),
            x: 100,
            y: 0,
            width: 320,
            height: 200,
            primary: true,
        };
        let mon2 = MonitorInfo {
            index: 1,
            name: "Screen 2".into(),
            x: 420,
            y: 0,
            width: 320,
            height: 200,
            primary: false,
        };
        let monitors = [mon.clone(), mon2.clone()];
        let mut layouts = LayoutStore::default();
        // One context per screen window, as each is its own viewport.
        let ctxs = [egui::Context::default(), egui::Context::default()];
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1800.0, 600.0));
        let mut frame = |s: &mut OpenSession, m: &MonitorInfo, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctxs[m.index as usize].run_ui(raw, |ui| {
                monitor_window(ui, s, m, "m1", "fp", &mut layouts);
            });
            out.textures_delta.clear();
            drawn_texts(&out)
        };
        // Clicks the button whose text starts with `label` in screen `m`'s window.
        type Draw<'a> =
            dyn FnMut(&mut OpenSession, &MonitorInfo, Vec<egui::Event>) -> Vec<(String, Pos2)> + 'a;
        let click_button = |frame: &mut Draw, s: &mut OpenSession, m: &MonitorInfo, label: &str| {
            frame(s, m, vec![]);
            let at = frame(s, m, vec![])
                .into_iter()
                .find(|t| t.0.trim().starts_with(label))
                .unwrap_or_else(|| panic!("no {label:?} in screen {}", m.index))
                .1
                + Vec2::new(5.0, 5.0);
            let click = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(s, m, vec![egui::Event::PointerMoved(at)]);
            frame(s, m, vec![click(true)]);
            frame(s, m, vec![click(false)]);
            // Away again, so the next button found isn't hovered by accident.
            frame(s, m, vec![egui::Event::PointerGone]);
        };
        // People and temporary links: no button.
        s.can_record = false;
        frame(&mut s, &mon, vec![]);
        assert!(
            !frame(&mut s, &mon, vec![])
                .iter()
                .any(|t| t.0.trim() == "Rec")
        );

        // "Rec" in the first screen's window starts both screens.
        s.can_record = true;
        click_button(&mut frame, &mut s, &mon, "Rec");
        assert!(std::mem::take(&mut s.record_toggle));
        let started = s.toggle_recording(&monitors);
        assert_eq!(started.len(), 2, "{started:?}");
        assert_eq!(s.recordings.len(), 2);
        let paths: Vec<PathBuf> = [0u8, 1]
            .iter()
            .map(|i| s.recordings[i].rec.path().to_path_buf())
            .collect();
        assert_ne!(paths[0], paths[1], "each screen has its own file");
        for (said, path) in started.iter().zip(&paths) {
            assert!(said.contains(&path.display().to_string()), "{said}");
            assert!(path.starts_with(std::env::temp_dir()));
            assert_eq!(path.extension().unwrap(), "mp4");
        }
        // Both windows say they are recording.
        for m in &monitors {
            frame(&mut s, m, vec![]);
            let texts = frame(&mut s, m, vec![]);
            assert!(
                texts.iter().any(|t| t.0.trim().starts_with("Stop rec 0:0")),
                "screen {} says it is recording: {texts:?}",
                m.index
            );
        }
        // The second screen gets its own pictures.
        {
            let mut sh = s.handle.shared.lock().unwrap();
            let c = sh.canvases.entry(1).or_default();
            c.frame = Some(Frame::filled(160, 100, [0, 200, 0, 255]));
            c.generation += 1;
        }

        // The screen as the connection shows it (half size), with the pointer.
        let show = |s: &OpenSession, color: [u8; 4], pointer: (i32, i32)| {
            let mut sh = s.handle.shared.lock().unwrap();
            let c = sh.canvases.entry(0).or_default();
            c.frame = Some(Frame::filled(160, 100, color));
            c.generation += 1;
            sh.pointer_shapes
                .insert(7, crate::desktop::PointerImage::arrow());
            sh.pointer = Some((pointer.0, pointer.1, 7));
        };
        show(&s, [0, 0, 200, 255], (200, 100));
        let (wait, failed) = s.record_step(&monitors);
        assert!(wait.is_none() && failed.is_empty());
        assert_eq!(s.recordings[&0].rec.pushed, 1);
        assert_eq!(s.recordings[&1].rec.pushed, 1);
        // Nothing changed: nothing recorded.
        std::thread::sleep(Duration::from_millis(80));
        s.record_step(&[mon.clone()]);
        assert_eq!(s.recordings[&0].rec.pushed, 1);
        // Only the pointer moved: recorded, but not sooner than the frame rate allows.
        show(&s, [0, 0, 200, 255], (220, 120));
        s.record_step(&[mon.clone()]);
        assert_eq!(s.recordings[&0].rec.pushed, 2);
        show(&s, [200, 0, 0, 255], (220, 120));
        let (wait, _) = s.record_step(&[mon.clone()]);
        assert!(
            wait.is_some_and(|w| w > Duration::ZERO),
            "asks to look again"
        );
        assert_eq!(s.recordings[&0].rec.pushed, 2);
        std::thread::sleep(wait.unwrap());
        s.record_step(&[mon.clone()]);
        assert_eq!(s.recordings[&0].rec.pushed, 3);

        // "Stop rec" in the second screen's window stops both: two videos.
        click_button(&mut frame, &mut s, &mon2, "Stop rec");
        assert!(std::mem::take(&mut s.record_toggle));
        let saved = s.toggle_recording(&monitors);
        let expect: Vec<String> = paths
            .iter()
            .map(|p| format!("Recording saved: {}", p.display()))
            .collect();
        assert_eq!(saved, expect);
        assert!(s.recordings.is_empty());
        for path in &paths {
            let data = std::fs::read(path).unwrap();
            assert_eq!(&data[4..8], b"ftyp");
            assert!(
                data.windows(4).any(|w| w == b"moov"),
                "the index is written"
            );
            std::fs::remove_file(path).unwrap();
        }
        // Both windows offer "Rec" again.
        for m in &monitors {
            frame(&mut s, m, vec![]);
            assert!(frame(&mut s, m, vec![]).iter().any(|t| t.0.trim() == "Rec"));
        }

        // Closing the connection while recording finishes every file.
        let started = s.toggle_recording(&monitors);
        assert_eq!(started.len(), 2, "{started:?}");
        let paths: Vec<PathBuf> = [0u8, 1]
            .iter()
            .map(|i| s.recordings[i].rec.path().to_path_buf())
            .collect();
        let saved = s.stop_recordings();
        assert_eq!(saved.len(), 2, "{saved:?}");
        assert!(s.recordings.is_empty());
        for path in &paths {
            assert!(path.exists());
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn recording_times_read_like_a_clock() {
        assert_eq!(record_time(Duration::from_secs(5)), "0:05");
        assert_eq!(record_time(Duration::from_secs(65)), "1:05");
        assert_eq!(record_time(Duration::from_secs(3723)), "1:02:03");
    }
}
