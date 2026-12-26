use super::focus::{self, Focus, FocusCheck};
use super::landed::{Arrival, Landing};
use super::split::split_for_terminal;
use super::{restore, TextInjector};
use crate::config::{InjectConfig, TerminalPasteConfig};
use anyhow::Context;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Returns true when `tool` resolves on `PATH` to a non-system executable
/// (e.g. a test harness stubbing `pbcopy` or `osascript` in a scratch dir).
/// Checked once per process so production runs pay zero filesystem overhead.
fn path_is_shimmed(tool: &str, system_path: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(tool);
        if candidate.is_file() {
            return candidate != Path::new(system_path);
        }
    }
    false
}

static OSASCRIPT_SHIMMED: LazyLock<bool> =
    LazyLock::new(|| path_is_shimmed("osascript", "/usr/bin/osascript"));
static PBCOPY_SHIMMED: LazyLock<bool> =
    LazyLock::new(|| path_is_shimmed("pbcopy", "/usr/bin/pbcopy"));
static PBPASTE_SHIMMED: LazyLock<bool> =
    LazyLock::new(|| path_is_shimmed("pbpaste", "/usr/bin/pbpaste"));

pub fn pbcopy_is_shimmed() -> bool {
    *PBCOPY_SHIMMED
}

pub fn pbpaste_is_shimmed() -> bool {
    *PBPASTE_SHIMMED
}

pub const APPLESCRIPT_PASTE_CHORD: &str = r#"
    tell application "System Events"
        keystroke "v" using command down
    end tell
"#;

/// Builds AppleScript command string to set clipboard contents to a PNG file.
pub fn build_set_image_applescript(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(r#"set the clipboard to (read (POSIX file "{escaped}") as «class PNGf»)"#)
}

pub use super::format_image_paths_for_cli;

/// Selects the last captured screenshot image from a session image list.
#[allow(dead_code)]
pub fn select_last_session_image(images: &[PathBuf]) -> Option<&Path> {
    images.last().map(|p| p.as_path())
}

/// Checks whether the frontmost application is a terminal emulator or CLI prompt.
pub fn is_terminal_app(bundle_id: Option<&str>, app_name: Option<&str>) -> bool {
    let terminal_ids = [
        "com.apple.terminal",
        "com.googlecode.iterm2",
        "net.kovidgoyal.kitty",
        "io.alacritty",
        "org.alacritty",
        "com.mitchellh.ghostty",
        "com.github.wez.wezterm",
        "dev.warp.warp-stable",
        "dev.warp.warp",
        "co.zeit.hyper",
        "org.tabby",
        "com.termius-danilook.mac",
    ];

    if let Some(id) = bundle_id {
        let id_lower = id.to_lowercase();
        if terminal_ids
            .iter()
            .any(|t| id_lower == *t || id_lower.contains(t))
        {
            return true;
        }
        if id_lower.contains("terminal")
            || id_lower.contains("iterm")
            || id_lower.contains("ghostty")
            || id_lower.contains("kitty")
            || id_lower.contains("alacritty")
            || id_lower.contains("wezterm")
            || id_lower.contains("warp")
        {
            return true;
        }
    }

    if let Some(name) = app_name {
        let name_lower = name.to_lowercase();
        if name_lower.contains("terminal")
            || name_lower.contains("iterm")
            || name_lower.contains("ghostty")
            || name_lower.contains("kitty")
            || name_lower.contains("alacritty")
            || name_lower.contains("wezterm")
            || name_lower.contains("warp")
        {
            return true;
        }
    }

    false
}

/// Detects the frontmost application's bundle identifier and localized name in-process via NSWorkspace.
pub fn detect_frontmost_app_info() -> (Option<String>, Option<String>) {
    if *OSASCRIPT_SHIMMED {
        return detect_frontmost_app_via_osascript();
    }
    let (bundle_id, name, _pid) = restore::macos_pasteboard::frontmost_app();
    (bundle_id, name)
}

fn detect_frontmost_app_via_osascript() -> (Option<String>, Option<String>) {
    let jxa = r#"ObjC.import("AppKit"); const app = $.NSWorkspace.sharedWorkspace.frontmostApplication; app ? ((app.bundleIdentifier ? app.bundleIdentifier.js : "") + "\t" + (app.localizedName ? app.localizedName.js : "")) : """#;
    let applescript = r#"tell application "System Events"
        set frontApp to first application process whose frontmost is true
        set appName to name of frontApp
        set appId to bundle identifier of frontApp
        if appId is missing value then set appId to ""
        return appId & tab & appName
    end tell"#;
    for args in [&["-l", "JavaScript", "-e", jxa][..], &["-e", applescript]] {
        if let Ok(output) = Command::new("osascript").args(args).output() {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stdout = stdout.trim_end_matches(['\r', '\n']);
                if let Some((id, name)) = stdout.split_once('\t') {
                    let id = Some(id.trim())
                        .filter(|id| !id.is_empty())
                        .map(String::from);
                    let name = Some(name.trim())
                        .filter(|name| !name.is_empty())
                        .map(String::from);
                    if id.is_some() || name.is_some() {
                        return (id, name);
                    }
                }
            }
        }
    }
    (None, None)
}

/// Returns an opaque token identifying the frontmost app (`PID:<pid>`), or
/// `None` when unavailable. Runs in-process in microseconds, so it is asked
/// before the clipboard is written again for the next piece of a paste. The
/// window itself is checked right before each Cmd+V ([`Focus::check`]).
pub fn frontmost_app_token() -> Option<String> {
    focus::front_pid().map(|p| format!("PID:{p}"))
}

/// Whether to paste into the frontmost app as a terminal: `exclude_apps`
/// wins, then `extra_apps`, then the built-in terminal list. Patterns are
/// case-insensitive substrings of the app name or bundle id.
pub fn is_terminal_target(
    bundle_id: Option<&str>,
    app_name: Option<&str>,
    cfg: &TerminalPasteConfig,
) -> bool {
    let name = app_name.unwrap_or("").to_lowercase();
    let id = bundle_id.unwrap_or("").to_lowercase();
    let matches = |pattern: &String| {
        let p = pattern.trim().to_lowercase();
        !p.is_empty() && (name.contains(&p) || id.contains(&p))
    };
    if cfg.exclude_apps.iter().any(matches) {
        return false;
    }
    cfg.extra_apps.iter().any(matches) || is_terminal_app(bundle_id, app_name)
}

/// One clipboard write followed by one Cmd+V.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Paste {
    Text(String),
    /// A screenshot's quoted path typed into a terminal; Claude Code turns a
    /// paste that is only an image path into an attached image.
    ImagePath {
        text: String,
        path: PathBuf,
    },
    /// GUI apps: the PNG itself on the clipboard.
    Image(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Terminal,
    Other,
}

/// Today's single terminal paste: the text, with quoted screenshot paths after it.
fn single_terminal_paste(text: &str, images: &[PathBuf]) -> Option<Paste> {
    let full = if images.is_empty() {
        text.to_string()
    } else if text.trim().is_empty() {
        format_image_paths_for_cli(images)
    } else {
        format!("{text} {}", format_image_paths_for_cli(images))
    };
    (!full.is_empty()).then_some(Paste::Text(full))
}

/// Plans the pastes that deliver `text` and screenshots to the frontmost app.
pub fn plan_pastes(
    text: &str,
    images: &[PathBuf],
    target: Target,
    cfg: &TerminalPasteConfig,
) -> Vec<Paste> {
    match target {
        Target::Other => (!text.is_empty())
            .then(|| Paste::Text(text.to_string()))
            .into_iter()
            .chain(images.iter().cloned().map(Paste::Image))
            .collect(),
        Target::Terminal => {
            if !cfg.split_paste {
                return single_terminal_paste(text, images).into_iter().collect();
            }
            let body = if images.is_empty() {
                text.to_string()
            } else if text.trim().is_empty() {
                String::new()
            } else {
                format!("{text} ")
            };
            let pieces = split_for_terminal(&body, cfg.budget());
            if pieces.len() > cfg.max_pieces {
                return single_terminal_paste(text, images).into_iter().collect();
            }
            let mut pastes: Vec<Paste> = pieces
                .into_iter()
                .map(|p| Paste::Text(p.to_string()))
                .collect();
            for (i, path) in images.iter().enumerate() {
                let quoted = format!("\"{}\"", path.to_string_lossy());
                pastes.push(Paste::ImagePath {
                    text: if i == 0 { quoted } else { format!(" {quoted}") },
                    path: path.clone(),
                });
            }
            pastes
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    Continue,
    FocusChanged,
    ClipboardChanged,
}

/// Decides whether the next paste may go ahead. A changed clipboard wins over
/// a changed focus: the user's own copy must never be overwritten or restored over.
pub fn check_guard(
    initial_front: Option<&str>,
    current_front: Option<&str>,
    expected_change_count: Option<i64>,
    current_change_count: Option<i64>,
) -> Guard {
    if let (Some(expected), Some(current)) = (expected_change_count, current_change_count) {
        if expected != current {
            return Guard::ClipboardChanged;
        }
    }
    if let (Some(initial), Some(current)) = (initial_front, current_front) {
        if initial != current {
            return Guard::FocusChanged;
        }
    }
    Guard::Continue
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptReason {
    /// The keyboard is no longer in the window the user was speaking into.
    FocusChanged,
    /// macOS could not say which window has the keyboard.
    WindowUnknown,
    /// The user copied something between two pieces.
    ClipboardChanged,
    /// macOS has not granted Bolo what pressing Cmd+V needs.
    NoPermission,
    /// Pressing Cmd+V failed.
    PasteFailed,
}

impl InterruptReason {
    /// The `detail` of the pill's `paste-interrupted` event.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FocusChanged => "focus-changed",
            Self::WindowUnknown => "window-unknown",
            Self::ClipboardChanged => "clipboard-changed",
            Self::NoPermission => "no-permission",
            Self::PasteFailed => "paste-failed",
        }
    }
}

/// Where the user turns on what pasting needs. Bolo is a bare binary, so macOS
/// may list the app that started it instead.
pub const ACCESSIBILITY_FIX: &str = "open System Settings > Privacy & Security > Accessibility and turn on Bolo, or the app that starts it, such as Terminal.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteOutcome {
    /// The words are in the field.
    Done,
    /// Cmd+V was pressed, but the app has not shown the words yet or cannot.
    Sent,
    Interrupted {
        pasted: usize,
        total: usize,
        reason: InterruptReason,
    },
}

impl PasteOutcome {
    /// The notification text for an interrupted paste.
    pub fn notice(&self) -> Option<String> {
        match self {
            PasteOutcome::Done | PasteOutcome::Sent => None,
            PasteOutcome::Interrupted {
                pasted,
                total,
                reason,
            } => Some(match reason {
                InterruptReason::FocusChanged if *pasted > 0 => format!(
                    "Focus changed - pasted {pasted} of {total} parts. The whole dictation is copied: press Cmd+V where you want it."
                ),
                InterruptReason::FocusChanged => {
                    "You switched windows, so Bolo did not paste. Copied. Press Cmd+V where you want it."
                        .to_string()
                }
                InterruptReason::WindowUnknown => {
                    "Bolo could not tell which window you were in, so it did not paste. Copied. Press Cmd+V where you want it."
                        .to_string()
                }
                InterruptReason::ClipboardChanged => format!(
                    "Clipboard changed - pasted {pasted} of {total} parts and kept your new copy. Alt+I inserts the whole dictation again."
                ),
                InterruptReason::NoPermission => format!(
                    "Copied, not pasted: macOS has not allowed Bolo to paste. To fix this, {ACCESSIBILITY_FIX} Until then, press Cmd+V where you want the text."
                ),
                InterruptReason::PasteFailed => {
                    "Bolo could not press Cmd+V. Copied. Press Cmd+V where you want it.".to_string()
                }
            }),
        }
    }
}

pub struct MacOsTextInjector {
    restore_clipboard: bool,
    restore_delay_ms: u64,
    terminal: TerminalPasteConfig,
}

impl MacOsTextInjector {
    pub fn new(cfg: &InjectConfig) -> Self {
        Self {
            restore_clipboard: cfg.restore_clipboard,
            restore_delay_ms: cfg.restore_delay_ms,
            terminal: cfg.terminal.clone(),
        }
    }

    pub async fn inject_with_images(
        &mut self,
        text: &str,
        images: &[PathBuf],
    ) -> anyhow::Result<PasteOutcome> {
        self.inject_into(text, images, None, Focus::now(), || {})
            .await
    }

    /// Pastes `text` and `images` into `target` only. When the keyboard has
    /// moved on, or `target` is `None` because it could not be identified, the
    /// text is left on the clipboard instead. `missing` is called, later and on
    /// another thread, when the field stays as it was.
    pub async fn inject_into(
        &mut self,
        text: &str,
        images: &[PathBuf],
        active_app: Option<&crate::vocab::ActiveApp>,
        target: Option<Focus>,
        missing: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<PasteOutcome> {
        let text = text.to_owned();
        let images = images.to_vec();
        let restore_after = self
            .restore_clipboard
            .then(|| Duration::from_millis(self.restore_delay_ms));
        let terminal = self.terminal.clone();
        let predetected_app = active_app.map(|a| (a.bundle_id.clone(), a.name.clone()));

        tokio::task::spawn_blocking(move || {
            inject_macos_blocking_with_app(
                &text,
                &images,
                restore_after,
                &terminal,
                predetected_app,
                target,
                missing,
            )
        })
        .await?
    }

    pub async fn inject_with_image(
        &mut self,
        text: &str,
        image_path: Option<&Path>,
    ) -> anyhow::Result<PasteOutcome> {
        let images = image_path
            .map(|p| vec![p.to_path_buf()])
            .unwrap_or_default();
        self.inject_with_images(text, &images).await
    }
}

#[async_trait::async_trait]
impl TextInjector for MacOsTextInjector {
    async fn inject(&mut self, text: &str) -> anyhow::Result<()> {
        MacOsTextInjector::inject_with_images(self, text, &[]).await?;
        Ok(())
    }

    async fn inject_with_images(&mut self, text: &str, images: &[PathBuf]) -> anyhow::Result<()> {
        MacOsTextInjector::inject_with_images(self, text, images).await?;
        Ok(())
    }

    async fn inject_with_image(
        &mut self,
        text: &str,
        image_path: Option<&Path>,
    ) -> anyhow::Result<()> {
        MacOsTextInjector::inject_with_image(self, text, image_path).await?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "macos"
    }
}

/// Synthesizes Cmd+<keycode> directly via CoreGraphics HID events (sub-ms,
/// zero subprocess spawns). Returns false only if CoreGraphics refuses to
/// allocate the event objects.
pub fn post_cmd_key(keycode: u16) -> bool {
    use std::os::raw::c_void;

    const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    unsafe {
        let source = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE);
        let down = CGEventCreateKeyboardEvent(source, keycode, true);
        let up = CGEventCreateKeyboardEvent(source, keycode, false);
        let ok = !down.is_null() && !up.is_null();
        if ok {
            CGEventSetFlags(down, K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventSetFlags(up, K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
        }
        if !down.is_null() {
            CFRelease(down);
        }
        if !up.is_null() {
            CFRelease(up);
        }
        if !source.is_null() {
            CFRelease(source);
        }
        ok
    }
}

/// Puts `text` on the clipboard in-process via NSPasteboard, falling back to `pbcopy`.
fn copy_text(text: &str) -> anyhow::Result<()> {
    if !*PBCOPY_SHIMMED && restore::macos_pasteboard::set_string(text) {
        return Ok(());
    }
    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to run pbcopy")?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(text.as_bytes())?;
    let status = child.wait()?;
    anyhow::ensure!(status.success(), "pbcopy exited with {status}");
    Ok(())
}

/// Puts the PNG at `path` on the clipboard in-process via NSPasteboard, falling
/// back to `osascript`.
fn copy_image(path: &Path) -> anyhow::Result<()> {
    if !*OSASCRIPT_SHIMMED {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read screenshot image {}", path.display()))?;
        if restore::macos_pasteboard::set_data("public.png", &bytes) {
            return Ok(());
        }
    }
    let script = build_set_image_applescript(path);
    let status = Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to set clipboard image via osascript")?;
    anyhow::ensure!(
        status.success(),
        "osascript image copy exited with {status}"
    );
    Ok(())
}

/// Sends Cmd+V to the frontmost app via CoreGraphics, falling back to `osascript`.
fn send_paste_chord() -> anyhow::Result<()> {
    const K_VK_ANSI_V: u16 = 9;
    if !*OSASCRIPT_SHIMMED && post_cmd_key(K_VK_ANSI_V) {
        return Ok(());
    }
    let status = Command::new("osascript")
        .arg("-e")
        .arg(APPLESCRIPT_PASTE_CHORD)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to run osascript")?;
    anyhow::ensure!(status.success(), "osascript exited with {status}");
    Ok(())
}

/// Sends Cmd+C to the frontmost app via CoreGraphics, falling back to `osascript`.
pub fn send_copy_chord() {
    const K_VK_ANSI_C: u16 = 8;
    if !*OSASCRIPT_SHIMMED && post_cmd_key(K_VK_ANSI_C) {
        return;
    }
    let applescript = r#"
        tell application "System Events"
            keystroke "c" using command down
        end tell
    "#;
    let _ = Command::new("osascript")
        .arg("-e")
        .arg(applescript)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Waits up to 500 ms for a screenshot the capture thread may still be writing.
fn wait_for_file(path: &Path) -> bool {
    let start = Instant::now();
    while !path.exists() && start.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn inject_macos_blocking(
    text: &str,
    images: &[PathBuf],
    restore_clipboard: bool,
    restore_delay_ms: u64,
    terminal_cfg: &TerminalPasteConfig,
) -> anyhow::Result<PasteOutcome> {
    inject_macos_blocking_with_app(
        text,
        images,
        restore_clipboard.then(|| Duration::from_millis(restore_delay_ms)),
        terminal_cfg,
        None,
        Focus::now(),
        || {},
    )
}

/// What a paste needs from the Mac, so its rules can be tested without
/// touching the user's windows or clipboard.
trait Desktop {
    /// Whether macOS lets Bolo press Cmd+V.
    fn may_paste(&mut self) -> bool;
    /// Whether the keyboard is still where the user was speaking.
    fn check_target(&mut self) -> FocusCheck;
    fn front_app(&mut self) -> Option<String>;
    fn change_count(&mut self) -> Option<i64>;
    /// Puts one paste on the clipboard.
    fn write(&mut self, paste: &Paste) -> anyhow::Result<()>;
    fn press_cmd_v(&mut self) -> anyhow::Result<()>;
    /// Lets the app read the previous paste before the clipboard changes again.
    fn settle(&mut self);
}

/// How long a result waits for the words to show in the field, so that it can
/// say so. The next dictation cannot start before.
const SHOWN: Duration = Duration::from_millis(300);
/// How long the words stay on the clipboard for an app that does not say what
/// it does with them.
const UNSEEN: Duration = Duration::from_secs(3);
/// How long they stay for an app whose field has not changed at all: it has
/// not come to Cmd+V yet.
const NOT_YET: Duration = Duration::from_secs(10);

/// The user's clipboard, while a dictation is on it.
static WAITING: Mutex<Option<restore::Waiting>> = Mutex::new(None);

/// The text the user copied last, also while Bolo's words are on the clipboard.
pub fn users_text() -> Option<String> {
    restore::Waiting::text(
        &WAITING.lock().unwrap(),
        restore::get_clipboard_change_count(),
        restore::macos_pasteboard::get_string,
    )
}

/// Bolo is about to end: nobody is left to give the user's clipboard back later.
pub fn give_clipboard_back() {
    let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(words) = waiting.as_ref().map(|it| it.words) {
        give_back(&mut waiting, words);
    }
}

/// Gives the user's clipboard back if the words with this change count are
/// still on it.
fn give_back(waiting: &mut Option<restore::Waiting>, words: Option<i64>) {
    let count = restore::get_clipboard_change_count();
    if let Some(original) = restore::Waiting::finish(waiting, words, count) {
        restore::restore_clipboard(&original);
    }
}

struct Mac {
    target: Option<Focus>,
    settle: Duration,
    is_terminal: bool,
    /// The user's clipboard, when it is to be given back.
    original: Option<restore::ClipboardSnapshot>,
    /// The last paste, when it is one a field can show.
    landing: Option<Landing>,
}

impl Desktop for Mac {
    fn may_paste(&mut self) -> bool {
        // A stubbed `osascript` presses the keys instead of this process.
        *OSASCRIPT_SHIMMED || focus::may_paste()
    }

    fn check_target(&mut self) -> FocusCheck {
        self.target
            .as_ref()
            .map_or(FocusCheck::Unknown, Focus::check)
    }

    fn front_app(&mut self) -> Option<String> {
        frontmost_app_token()
    }

    fn change_count(&mut self) -> Option<i64> {
        restore::get_clipboard_change_count()
    }

    fn write(&mut self, paste: &Paste) -> anyhow::Result<()> {
        self.landing = match paste {
            Paste::Text(text) if !*OSASCRIPT_SHIMMED => Some(Landing::expect(text)),
            _ => None,
        };
        match paste {
            Paste::Text(s) => copy_text(s),
            Paste::ImagePath { text, path } => {
                // Past the wait the path is pasted anyway; it then stays plain text.
                wait_for_file(path);
                copy_text(text)
            }
            Paste::Image(path) => {
                anyhow::ensure!(
                    wait_for_file(path),
                    "screenshot image not found at {}",
                    path.display()
                );
                copy_image(path)
            }
        }?;
        if let Some(original) = &self.original {
            *WAITING.lock().unwrap() = Some(restore::Waiting {
                original: original.clone(),
                words: restore::get_clipboard_change_count(),
            });
        }
        Ok(())
    }

    fn press_cmd_v(&mut self) -> anyhow::Result<()> {
        send_paste_chord()
    }

    fn settle(&mut self) {
        std::thread::sleep(self.settle);
        // A terminal's field says little about what is typed in it.
        if let Some(landing) = self.landing.as_ref().filter(|_| !self.is_terminal) {
            landing.wait(UNSEEN);
        }
    }
}

/// Pastes `pastes` in order, each only while the keyboard is where the user
/// was speaking. When it cannot go on, `whole` is left on the clipboard for the
/// user to paste, except over something they copied meanwhile.
fn deliver(
    desktop: &mut dyn Desktop,
    pastes: &[Paste],
    whole: Option<&Paste>,
    clipboard: &mut restore::ClipboardStateMachine,
) -> anyhow::Result<PasteOutcome> {
    let stop = |desktop: &mut dyn Desktop, pasted, reason| {
        if let Some(whole) = whole {
            desktop.write(whole)?;
        }
        Ok(PasteOutcome::Interrupted {
            pasted,
            total: pastes.len(),
            reason,
        })
    };
    if !desktop.may_paste() {
        return stop(desktop, 0, InterruptReason::NoPermission);
    }
    let initial_front = if pastes.len() > 1 {
        desktop.front_app()
    } else {
        None
    };
    let mut last_cc: Option<i64> = None;
    for (index, paste) in pastes.iter().enumerate() {
        if index > 0 {
            desktop.settle();
            match check_guard(
                initial_front.as_deref(),
                desktop.front_app().as_deref(),
                last_cc,
                desktop.change_count(),
            ) {
                Guard::Continue => {}
                Guard::FocusChanged => {
                    return stop(desktop, index, InterruptReason::FocusChanged);
                }
                Guard::ClipboardChanged => {
                    return Ok(PasteOutcome::Interrupted {
                        pasted: index,
                        total: pastes.len(),
                        reason: InterruptReason::ClipboardChanged,
                    });
                }
            }
        }

        if let Err(e) = desktop.write(paste) {
            if matches!(paste, Paste::Image(_)) {
                eprintln!("[inject] screenshot image paste failed (soft failure): {e:#}");
                continue;
            }
            return Err(e);
        }
        last_cc = desktop.change_count();
        clipboard.record_paste(last_cc);

        // Last thing before the key press, so nothing slow comes between them.
        match desktop.check_target() {
            FocusCheck::Same => {}
            FocusCheck::Changed => return stop(desktop, index, InterruptReason::FocusChanged),
            FocusCheck::Unknown => return stop(desktop, index, InterruptReason::WindowUnknown),
        }
        if let Err(e) = desktop.press_cmd_v() {
            if matches!(paste, Paste::Image(_)) {
                eprintln!("[inject] screenshot image paste failed (soft failure): {e:#}");
                continue;
            }
            eprintln!("[inject] Cmd+V failed: {e:#}");
            return stop(desktop, index, InterruptReason::PasteFailed);
        }
    }
    Ok(PasteOutcome::Done)
}

/// What one Cmd+V by the user should paste when Bolo could not: the whole text,
/// with the screenshot paths a terminal would have got.
fn whole_paste(text: &str, images: &[PathBuf], target: Target) -> Option<Paste> {
    match target {
        Target::Terminal => single_terminal_paste(text, images),
        Target::Other if text.is_empty() => images.last().cloned().map(Paste::Image),
        Target::Other => Some(Paste::Text(text.to_string())),
    }
}

fn inject_macos_blocking_with_app(
    text: &str,
    images: &[PathBuf],
    restore_after: Option<Duration>,
    terminal_cfg: &TerminalPasteConfig,
    predetected_app: Option<(Option<String>, Option<String>)>,
    focus: Option<Focus>,
    missing: impl FnOnce() + Send + 'static,
) -> anyhow::Result<PasteOutcome> {
    let (bundle_id, app_name) = predetected_app.unwrap_or_else(detect_frontmost_app_info);
    let is_terminal = is_terminal_target(bundle_id.as_deref(), app_name.as_deref(), terminal_cfg);
    let target = if is_terminal {
        Target::Terminal
    } else {
        Target::Other
    };

    let pastes = plan_pastes(text, images, target, terminal_cfg);
    if pastes.is_empty() {
        return Ok(PasteOutcome::Done);
    }

    let mut sm = restore::ClipboardStateMachine::new();
    if restore_after.is_some() {
        let waiting = WAITING.lock().unwrap();
        sm.record_snapshot(restore::Waiting::users(
            &waiting,
            restore::get_clipboard_change_count(),
            restore::snapshot_clipboard,
        ));
    }
    let settle = Duration::from_millis(if is_terminal {
        terminal_cfg.settle_ms
    } else {
        100
    });
    let mut mac = Mac {
        target: focus,
        settle,
        is_terminal,
        original: sm.snapshot().cloned(),
        landing: None,
    };
    let mut outcome = deliver(
        &mut mac,
        &pastes,
        whole_paste(text, images, target).as_ref(),
        &mut sm,
    )?;

    eprintln!(
        "[inject] target={} app={:?} pastes={} settle_ms={} outcome={}",
        if is_terminal { "terminal" } else { "other" },
        bundle_id,
        pastes.len(),
        settle.as_millis(),
        match &outcome {
            PasteOutcome::Done | PasteOutcome::Sent => "done".to_string(),
            PasteOutcome::Interrupted { pasted, reason, .. } =>
                format!("interrupted({reason:?}) after {pasted}"),
        }
    );

    // After an interrupted paste the clipboard holds what the user needs next.
    if outcome != PasteOutcome::Done {
        *WAITING.lock().unwrap() = None;
        return Ok(outcome);
    }
    let words = match (sm.state(), sm.snapshot()) {
        (
            restore::RestoreState::Pasted {
                expected_change_count,
            },
            Some(_),
        ) => Some(expected_change_count),
        _ => None,
    };
    let landing = mac.landing;
    let seen = landing.as_ref().is_some_and(|it| it.wait(SHOWN));
    if !seen && !*OSASCRIPT_SHIMMED {
        outcome = PasteOutcome::Sent;
    }

    // The user's clipboard comes back once the app has read the words, unless
    // the user or another dictation has changed it. Nobody waits for that.
    let least = restore_after.unwrap_or_default();
    std::thread::spawn(move || {
        let started = Instant::now();
        if !seen {
            let arrival = landing.map_or(Arrival::Unknown, |landing| loop {
                let arrival = landing.look();
                let limit = match arrival {
                    Arrival::Seen => Duration::ZERO,
                    Arrival::Missing if !is_terminal => NOT_YET,
                    _ => UNSEEN,
                };
                if started.elapsed() >= limit {
                    break arrival;
                }
                std::thread::sleep(Duration::from_millis(50));
            });
            eprintln!(
                "[inject] after {} ms: {arrival:?}",
                started.elapsed().as_millis()
            );
            if arrival == Arrival::Missing && !is_terminal {
                missing();
            }
            let limit = match arrival {
                Arrival::Unknown if !*OSASCRIPT_SHIMMED => UNSEEN.max(least),
                _ => least,
            };
            std::thread::sleep(limit.saturating_sub(started.elapsed()));
        }
        if let Some(words) = words {
            give_back(&mut WAITING.lock().unwrap(), words);
        }
    });

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::restore::{ClipboardItem, ClipboardSnapshot, RestoreState};
    use std::sync::{Mutex, MutexGuard};

    static CLIPBOARD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_live_paste_test() -> MutexGuard<'static, ()> {
        assert_eq!(
            std::env::var("BOLO_LIVE_PASTE_TESTS").as_deref(),
            Ok("1"),
            "Set BOLO_LIVE_PASTE_TESTS=1 with a scratch text field focused"
        );
        CLIPBOARD_TEST_LOCK.lock().unwrap()
    }

    #[test]
    fn test_is_terminal_app_detection() {
        assert!(is_terminal_app(Some("com.apple.Terminal"), None));
        assert!(is_terminal_app(Some("com.googlecode.iterm2"), None));
        assert!(is_terminal_app(Some("net.kovidgoyal.kitty"), None));
        assert!(is_terminal_app(Some("io.alacritty"), None));
        assert!(is_terminal_app(Some("com.mitchellh.ghostty"), None));
        assert!(is_terminal_app(Some("com.github.wez.wezterm"), None));
        assert!(is_terminal_app(Some("dev.warp.Warp-Stable"), None));
        assert!(is_terminal_app(None, Some("iTerm2")));
        assert!(is_terminal_app(None, Some("Ghostty")));
        assert!(is_terminal_app(None, Some("Terminal")));

        // Non-terminal apps
        assert!(!is_terminal_app(
            Some("com.google.Chrome"),
            Some("Google Chrome")
        ));
        assert!(!is_terminal_app(Some("com.apple.Safari"), Some("Safari")));
        assert!(!is_terminal_app(Some("com.openai.chat"), Some("ChatGPT")));
        assert!(!is_terminal_app(None, None));
    }

    #[test]
    fn test_format_image_paths_for_cli() {
        let empty: Vec<PathBuf> = Vec::new();
        assert_eq!(format_image_paths_for_cli(&empty), "");

        let single = vec![PathBuf::from("/tmp/session_1/context-1.png")];
        assert_eq!(
            format_image_paths_for_cli(&single),
            "\"/tmp/session_1/context-1.png\""
        );

        let multiple = vec![
            PathBuf::from("/tmp/session_1/context-1.png"),
            PathBuf::from("/tmp/session_1/context-2.png"),
        ];
        assert_eq!(
            format_image_paths_for_cli(&multiple),
            "\"/tmp/session_1/context-1.png\" \"/tmp/session_1/context-2.png\""
        );
    }

    #[test]
    fn test_select_last_session_image_selection() {
        // Case 1: No images captured
        let empty_images: Vec<PathBuf> = Vec::new();
        assert_eq!(select_last_session_image(&empty_images), None);

        // Case 2: Single image captured
        let single_image = vec![PathBuf::from("/tmp/session_1/context-1.png")];
        assert_eq!(
            select_last_session_image(&single_image),
            Some(Path::new("/tmp/session_1/context-1.png"))
        );

        // Case 3: Multiple images captured
        let multiple_images = vec![
            PathBuf::from("/tmp/session_1/context-1.png"),
            PathBuf::from("/tmp/session_1/context-2.png"),
            PathBuf::from("/tmp/session_1/context-3.png"),
        ];
        assert_eq!(
            select_last_session_image(&multiple_images),
            Some(Path::new("/tmp/session_1/context-3.png"))
        );
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from(format!("/tmp/session/{n}")))
            .collect()
    }

    fn text_of(pastes: &[Paste]) -> String {
        pastes
            .iter()
            .map(|p| match p {
                Paste::Text(t) => t.as_str(),
                Paste::ImagePath { text, .. } => text.as_str(),
                Paste::Image(_) => "",
            })
            .collect()
    }

    fn long_dictation() -> String {
        let para = "This is a sentence that goes on for a while. ".repeat(6);
        [para.as_str(); 4].join("\n\n")
    }

    #[test]
    fn test_is_terminal_target_defaults() {
        let cfg = TerminalPasteConfig::default();
        for id in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "net.kovidgoyal.kitty",
            "io.alacritty",
            "org.alacritty",
            "com.mitchellh.ghostty",
            "com.github.wez.wezterm",
            "dev.warp.Warp-Stable",
            "co.zeit.hyper",
            "org.tabby",
            "com.termius-danilook.mac",
        ] {
            assert!(is_terminal_target(Some(id), None, &cfg), "{id}");
        }
        for (id, name) in [
            ("com.microsoft.VSCode", "Code"),
            ("com.todesktop.230313mzl4w4u92", "Cursor"),
            ("com.google.antigravity-ide", "Antigravity"),
            ("dev.zed.Zed", "Zed"),
            ("com.jetbrains.intellij", "IntelliJ IDEA"),
            ("com.google.Chrome", "Google Chrome"),
            ("com.tinyspeck.slackmacgap", "Slack"),
            ("com.anthropic.claudefordesktop", "Claude"),
        ] {
            assert!(!is_terminal_target(Some(id), Some(name), &cfg), "{id}");
        }
        assert!(!is_terminal_target(None, None, &cfg));
    }

    #[test]
    fn test_is_terminal_target_extra_and_exclude() {
        let extra = TerminalPasteConfig {
            extra_apps: vec!["com.microsoft.VSCode".to_string()],
            ..Default::default()
        };
        assert!(is_terminal_target(
            Some("com.microsoft.VSCode"),
            Some("Code"),
            &extra
        ));
        assert!(is_terminal_target(
            None,
            Some("Visual Studio Code"),
            &TerminalPasteConfig {
                extra_apps: vec!["studio code".to_string()],
                ..Default::default()
            }
        ));
        assert!(!is_terminal_target(
            Some("dev.zed.Zed"),
            Some("Zed"),
            &extra
        ));

        // exclude beats extra and the built-in list
        let both = TerminalPasteConfig {
            extra_apps: vec!["com.microsoft.VSCode".to_string()],
            exclude_apps: vec!["vscode".to_string(), "Warp".to_string()],
            ..Default::default()
        };
        assert!(!is_terminal_target(
            Some("com.microsoft.VSCode"),
            Some("Code"),
            &both
        ));
        assert!(!is_terminal_target(
            Some("dev.warp.Warp-Stable"),
            Some("Warp"),
            &both
        ));
        assert!(is_terminal_target(
            Some("com.github.wez.wezterm"),
            None,
            &both
        ));

        // blank patterns match nothing
        let blank = TerminalPasteConfig {
            extra_apps: vec!["  ".to_string()],
            ..Default::default()
        };
        assert!(!is_terminal_target(
            Some("com.google.Chrome"),
            Some("Chrome"),
            &blank
        ));
    }

    #[test]
    fn test_plan_other_matches_today() {
        let cfg = TerminalPasteConfig::default();
        let imgs = paths(&["context-1.png", "context-2.png"]);
        assert_eq!(
            plan_pastes("Hello world", &[], Target::Other, &cfg),
            vec![Paste::Text("Hello world".to_string())]
        );
        assert_eq!(
            plan_pastes("Hello world", &imgs, Target::Other, &cfg),
            vec![
                Paste::Text("Hello world".to_string()),
                Paste::Image(imgs[0].clone()),
                Paste::Image(imgs[1].clone()),
            ]
        );
        assert_eq!(
            plan_pastes("", &imgs, Target::Other, &cfg),
            vec![Paste::Image(imgs[0].clone()), Paste::Image(imgs[1].clone())]
        );
        // The GUI path never splits, however long the text is.
        let long = long_dictation();
        assert_eq!(
            plan_pastes(&long, &[], Target::Other, &cfg),
            vec![Paste::Text(long)]
        );
        assert!(plan_pastes("", &[], Target::Other, &cfg).is_empty());
    }

    #[test]
    fn test_plan_terminal_without_split_is_todays_single_string() {
        let cfg = TerminalPasteConfig {
            split_paste: false,
            ..Default::default()
        };
        let imgs = paths(&["context-1.png", "context-2.png"]);
        let long = long_dictation();
        assert_eq!(
            plan_pastes(&long, &[], Target::Terminal, &cfg),
            vec![Paste::Text(long.clone())]
        );
        assert_eq!(
            plan_pastes("Explain these", &imgs, Target::Terminal, &cfg),
            vec![Paste::Text(
                "Explain these \"/tmp/session/context-1.png\" \"/tmp/session/context-2.png\""
                    .to_string()
            )]
        );
        assert_eq!(
            plan_pastes("   ", &imgs[..1], Target::Terminal, &cfg),
            vec![Paste::Text("\"/tmp/session/context-1.png\"".to_string())]
        );
    }

    #[test]
    fn test_plan_terminal_split_text_only() {
        let cfg = TerminalPasteConfig::default();
        assert_eq!(
            plan_pastes("short dictation", &[], Target::Terminal, &cfg),
            vec![Paste::Text("short dictation".to_string())]
        );
        let long = long_dictation();
        let plan = plan_pastes(&long, &[], Target::Terminal, &cfg);
        assert!(plan.len() > 1);
        assert_eq!(text_of(&plan), long);
        let budget = cfg.budget();
        for paste in &plan {
            let Paste::Text(t) = paste else {
                panic!("text only")
            };
            assert!(t.encode_utf16().count() <= budget.max_units);
            assert!(t.matches('\n').count() <= budget.max_breaks);
            assert!(!t.ends_with('\n'));
        }
    }

    #[test]
    fn test_plan_terminal_split_with_screenshots_rejoins_to_todays_string() {
        let cfg = TerminalPasteConfig::default();
        let imgs = paths(&["context-1.png", "context-2.png"]);
        let long = long_dictation();
        for text in [
            "Explain what is wrong in these two screenshots.",
            long.as_str(),
        ] {
            let plan = plan_pastes(text, &imgs, Target::Terminal, &cfg);
            let today = match single_terminal_paste(text, &imgs) {
                Some(Paste::Text(t)) => t,
                _ => unreachable!(),
            };
            assert_eq!(text_of(&plan), today);
            let n = plan.len();
            assert_eq!(
                plan[n - 2],
                Paste::ImagePath {
                    text: "\"/tmp/session/context-1.png\"".to_string(),
                    path: imgs[0].clone()
                }
            );
            assert_eq!(
                plan[n - 1],
                Paste::ImagePath {
                    text: " \"/tmp/session/context-2.png\"".to_string(),
                    path: imgs[1].clone()
                }
            );
            assert!(plan[..n - 2].iter().all(|p| matches!(p, Paste::Text(_))));
        }
    }

    #[test]
    fn test_plan_terminal_blank_text_with_screenshots_pastes_only_paths() {
        let cfg = TerminalPasteConfig::default();
        let imgs = paths(&["context-1.png", "context-2.png"]);
        for text in ["", "  \n "] {
            let plan = plan_pastes(text, &imgs, Target::Terminal, &cfg);
            assert_eq!(
                plan,
                vec![
                    Paste::ImagePath {
                        text: "\"/tmp/session/context-1.png\"".to_string(),
                        path: imgs[0].clone()
                    },
                    Paste::ImagePath {
                        text: " \"/tmp/session/context-2.png\"".to_string(),
                        path: imgs[1].clone()
                    },
                ]
            );
        }
    }

    #[test]
    fn test_plan_terminal_empty_and_whitespace_only() {
        let cfg = TerminalPasteConfig::default();
        assert!(plan_pastes("", &[], Target::Terminal, &cfg).is_empty());
        let off = TerminalPasteConfig {
            split_paste: false,
            ..Default::default()
        };
        assert!(plan_pastes("", &[], Target::Terminal, &off).is_empty());
        // Whitespace-only text without screenshots is pasted as is, like today.
        assert_eq!(
            plan_pastes("  ", &[], Target::Terminal, &cfg),
            vec![Paste::Text("  ".to_string())]
        );
    }

    #[test]
    fn test_plan_terminal_max_pieces_falls_back_to_one_paste() {
        let cfg = TerminalPasteConfig {
            max_pieces: 3,
            ..Default::default()
        };
        let imgs = paths(&["context-1.png"]);
        let long = "word ".repeat(1000); // 5000 units, 7 pieces
        assert!(split_for_terminal(&long, cfg.budget()).len() > 3);
        assert_eq!(
            plan_pastes(&long, &[], Target::Terminal, &cfg),
            vec![Paste::Text(long.clone())]
        );
        assert_eq!(
            plan_pastes(&long, &imgs, Target::Terminal, &cfg),
            vec![Paste::Text(format!(
                "{long} \"/tmp/session/context-1.png\""
            ))]
        );
        // Exactly max_pieces still splits.
        let at_limit = TerminalPasteConfig {
            max_pieces: split_for_terminal(&long, cfg.budget()).len(),
            ..Default::default()
        };
        assert!(plan_pastes(&long, &[], Target::Terminal, &at_limit).len() > 1);
    }

    #[test]
    fn test_check_guard() {
        // Same app, same clipboard
        assert_eq!(
            check_guard(Some("ASN:1"), Some("ASN:1"), Some(5), Some(5)),
            Guard::Continue
        );
        // Focus moved
        assert_eq!(
            check_guard(Some("ASN:1"), Some("ASN:2"), Some(5), Some(5)),
            Guard::FocusChanged
        );
        // Someone copied
        assert_eq!(
            check_guard(Some("ASN:1"), Some("ASN:1"), Some(5), Some(6)),
            Guard::ClipboardChanged
        );
        // Both: the user's copy wins, so nothing is restored over it
        assert_eq!(
            check_guard(Some("ASN:1"), Some("ASN:2"), Some(5), Some(6)),
            Guard::ClipboardChanged
        );
        // Unknown values never stop a paste
        assert_eq!(
            check_guard(None, Some("ASN:2"), None, None),
            Guard::Continue
        );
        assert_eq!(
            check_guard(Some("ASN:1"), None, Some(5), None),
            Guard::Continue
        );
    }

    /// A Mac with fakes for the windows, the clipboard and the keyboard.
    struct FakeMac {
        permitted: bool,
        /// The target check before each Cmd+V; the last answer repeats.
        checks: Vec<FocusCheck>,
        /// The user copies something after this many pastes.
        user_copies_after: Option<usize>,
        cmd_v_works: bool,
        clipboard: Paste,
        change_count: i64,
        /// What each Cmd+V pasted.
        pasted: Vec<Paste>,
    }

    impl FakeMac {
        fn new(checks: &[FocusCheck]) -> Self {
            Self {
                permitted: true,
                checks: checks.to_vec(),
                user_copies_after: None,
                cmd_v_works: true,
                clipboard: Paste::Text("the user's own copy".into()),
                change_count: 1,
                pasted: Vec::new(),
            }
        }

        fn deliver(&mut self, pastes: &[Paste], whole: &Paste) -> PasteOutcome {
            let mut clipboard = restore::ClipboardStateMachine::new();
            deliver(self, pastes, Some(whole), &mut clipboard).unwrap()
        }
    }

    impl Desktop for FakeMac {
        fn may_paste(&mut self) -> bool {
            self.permitted
        }
        fn check_target(&mut self) -> FocusCheck {
            if self.checks.len() > 1 {
                self.checks.remove(0)
            } else {
                self.checks[0]
            }
        }
        fn front_app(&mut self) -> Option<String> {
            // Two windows of one app: the app token alone never changes.
            Some("PID:1".into())
        }
        fn change_count(&mut self) -> Option<i64> {
            Some(self.change_count)
        }
        fn write(&mut self, paste: &Paste) -> anyhow::Result<()> {
            self.clipboard = paste.clone();
            self.change_count += 1;
            Ok(())
        }
        fn press_cmd_v(&mut self) -> anyhow::Result<()> {
            anyhow::ensure!(self.cmd_v_works, "no key events");
            self.pasted.push(self.clipboard.clone());
            Ok(())
        }
        fn settle(&mut self) {
            if self.user_copies_after == Some(self.pasted.len()) {
                self.clipboard = Paste::Text("copied meanwhile".into());
                self.change_count += 1;
            }
        }
    }

    fn pieces() -> (Vec<Paste>, Paste) {
        let pieces = ["one ", "two ", "three"].map(|t| Paste::Text(t.into()));
        (pieces.to_vec(), Paste::Text("one two three".into()))
    }

    fn stopped(pasted: usize, total: usize, reason: InterruptReason) -> PasteOutcome {
        PasteOutcome::Interrupted {
            pasted,
            total,
            reason,
        }
    }

    #[test]
    fn every_piece_is_pasted_while_the_window_keeps_the_keyboard() {
        let (pieces, whole) = pieces();
        let mut mac = FakeMac::new(&[FocusCheck::Same]);
        assert_eq!(mac.deliver(&pieces, &whole), PasteOutcome::Done);
        assert_eq!(mac.pasted, pieces);
    }

    #[test]
    fn a_single_paste_is_checked_too() {
        // The user switched windows while the speech was being transcribed.
        let whole = Paste::Text("private words".into());
        for (check, reason) in [
            (FocusCheck::Changed, InterruptReason::FocusChanged),
            (FocusCheck::Unknown, InterruptReason::WindowUnknown),
        ] {
            let mut mac = FakeMac::new(&[check]);
            let outcome = mac.deliver(std::slice::from_ref(&whole), &whole);
            assert_eq!(outcome, stopped(0, 1, reason));
            assert!(mac.pasted.is_empty(), "pasted into the wrong window");
            assert_eq!(mac.clipboard, whole, "the text waits for Cmd+V");
        }
    }

    #[test]
    fn a_window_change_between_pieces_stops_the_paste() {
        let (pieces, whole) = pieces();
        let mut mac = FakeMac::new(&[FocusCheck::Same, FocusCheck::Changed]);
        let outcome = mac.deliver(&pieces, &whole);
        assert_eq!(outcome, stopped(1, 3, InterruptReason::FocusChanged));
        assert_eq!(mac.pasted, pieces[..1]);
        assert_eq!(mac.clipboard, whole, "all of it, not the unpasted piece");
    }

    #[test]
    fn without_permission_nothing_is_reported_as_pasted() {
        let (pieces, whole) = pieces();
        let mut mac = FakeMac::new(&[FocusCheck::Same]);
        mac.permitted = false;
        let outcome = mac.deliver(&pieces, &whole);
        assert_eq!(outcome, stopped(0, 3, InterruptReason::NoPermission));
        assert!(mac.pasted.is_empty());
        assert_eq!(mac.clipboard, whole);
        let notice = outcome.notice().unwrap();
        assert!(notice.contains("Accessibility") && notice.contains("Cmd+V"));
    }

    #[test]
    fn a_failed_cmd_v_leaves_the_text_on_the_clipboard() {
        let (pieces, whole) = pieces();
        let mut mac = FakeMac::new(&[FocusCheck::Same]);
        mac.cmd_v_works = false;
        let outcome = mac.deliver(&pieces, &whole);
        assert_eq!(outcome, stopped(0, 3, InterruptReason::PasteFailed));
        assert_eq!(mac.clipboard, whole);
    }

    #[test]
    fn a_copy_the_user_makes_between_pieces_is_kept() {
        let (pieces, whole) = pieces();
        let mut mac = FakeMac::new(&[FocusCheck::Same]);
        mac.user_copies_after = Some(2);
        let outcome = mac.deliver(&pieces, &whole);
        assert_eq!(outcome, stopped(2, 3, InterruptReason::ClipboardChanged));
        assert_eq!(mac.clipboard, Paste::Text("copied meanwhile".into()));
    }

    #[test]
    fn what_waits_on_the_clipboard_is_what_the_target_would_have_got() {
        let imgs = paths(&["context-1.png", "context-2.png"]);
        assert_eq!(
            whole_paste("Explain", &imgs[..1], Target::Terminal),
            Some(Paste::Text(
                "Explain \"/tmp/session/context-1.png\"".to_string()
            ))
        );
        assert_eq!(
            whole_paste("Explain", &imgs, Target::Other),
            Some(Paste::Text("Explain".to_string()))
        );
        assert_eq!(
            whole_paste("", &imgs, Target::Other),
            Some(Paste::Image(imgs[1].clone()))
        );
    }

    #[test]
    fn test_paste_outcome_notices() {
        assert_eq!(PasteOutcome::Done.notice(), None);
        let focus = PasteOutcome::Interrupted {
            pasted: 3,
            total: 9,
            reason: InterruptReason::FocusChanged,
        };
        assert_eq!(
            focus.notice().unwrap(),
            "Focus changed - pasted 3 of 9 parts. The whole dictation is copied: press Cmd+V where you want it."
        );
        let clip = PasteOutcome::Interrupted {
            pasted: 2,
            total: 4,
            reason: InterruptReason::ClipboardChanged,
        };
        assert_eq!(
            clip.notice().unwrap(),
            "Clipboard changed - pasted 2 of 4 parts and kept your new copy. Alt+I inserts the whole dictation again."
        );
    }

    #[test]
    fn test_build_set_image_applescript_escaping() {
        let path = Path::new("/tmp/sessions/session_123/context-1.png");
        let script = build_set_image_applescript(path);
        assert!(script.contains("set the clipboard to (read (POSIX file \"/tmp/sessions/session_123/context-1.png\") as «class PNGf»)"));

        // Test escaping quotes and backslashes
        let path_with_quotes = Path::new("/tmp/test \"folder\"/image\\1.png");
        let escaped_script = build_set_image_applescript(path_with_quotes);
        assert!(escaped_script.contains(r#"/tmp/test \"folder\"/image\\1.png"#));
    }

    #[test]
    fn test_dual_paste_clipboard_state_machine_transitions() {
        let mut sm = restore::ClipboardStateMachine::new();
        assert_eq!(sm.state(), RestoreState::Idle);

        let initial_snapshot = ClipboardSnapshot {
            items: vec![ClipboardItem {
                mime_type: "public.utf8-plain-text".to_string(),
                data: b"Original user text".to_vec(),
            }],
            change_count: Some(50),
        };
        sm.record_snapshot(Some(initial_snapshot));
        assert_eq!(sm.state(), RestoreState::Snapshotted);

        // 1. Text paste sets clipboard -> change count becomes 51
        sm.record_paste(Some(51));
        assert_eq!(
            sm.state(),
            RestoreState::Pasted {
                expected_change_count: Some(51)
            }
        );

        // 2. Image paste 1 sets clipboard -> change count becomes 52
        sm.record_paste(Some(52));
        assert_eq!(
            sm.state(),
            RestoreState::Pasted {
                expected_change_count: Some(52)
            }
        );

        // 3. Image paste 2 sets clipboard -> change count becomes 53
        sm.record_paste(Some(53));
        assert_eq!(
            sm.state(),
            RestoreState::Pasted {
                expected_change_count: Some(53)
            }
        );

        // Verify restoration criteria:
        // - Matching the final image paste count (53) triggers restore
        assert!(sm.should_restore(Some(53)));
        // - Earlier paste counts (51, 52) do not restore
        assert!(!sm.should_restore(Some(51)));
        assert!(!sm.should_restore(Some(52)));
        // - Modified count (e.g. user copied text 54 during restore delay) prevents restore
        assert!(!sm.should_restore(Some(54)));

        // Complete restore
        sm.record_restored();
        assert_eq!(sm.state(), RestoreState::Restored);
    }

    #[test]
    #[ignore = "sends a real Cmd+V to the frontmost app and replaces the clipboard"]
    fn test_inject_macos_blocking_soft_failure_on_missing_image() {
        let _guard = lock_live_paste_test();
        // When image path does not exist, text paste still succeeds and function returns Ok(())
        let nonexistent = PathBuf::from("/tmp/nonexistent_screenshot_path_12345.png");
        let result = inject_macos_blocking(
            "Test text for soft failure",
            &[nonexistent],
            false,
            10,
            &TerminalPasteConfig::default(),
        );
        assert!(
            result.is_ok(),
            "Expected soft failure to return Ok(()), got: {:?}",
            result
        );
    }

    #[test]
    #[ignore = "sends a real Cmd+V to the frontmost app and replaces the clipboard"]
    fn test_inject_macos_blocking_with_real_image_and_restore() {
        let _guard = lock_live_paste_test();
        use std::io::Write;

        // Create a real minimal valid 1x1 PNG file in temp dir
        let temp_png = std::env::temp_dir().join(format!(
            "bolo_test_img_{}_{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4\x00\x00\x00\nIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
        std::fs::write(&temp_png, png_bytes).expect("write png");

        // Seed clipboard with known initial content
        let initial_text = format!("initial_user_clipboard_{}", std::process::id());
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .expect("pbcopy");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(initial_text.as_bytes())
            .unwrap();
        child.wait().unwrap();

        // Perform injection with image and restore enabled
        let res = inject_macos_blocking(
            "Hello with screenshot",
            std::slice::from_ref(&temp_png),
            true,
            50,
            &TerminalPasteConfig::default(),
        );
        assert!(res.is_ok(), "Injection with image failed: {:?}", res);

        // Sleep slightly to let the restore thread complete
        std::thread::sleep(UNSEEN + Duration::from_millis(500));

        // Read clipboard via pbpaste and verify initial content was restored
        let output = Command::new("pbpaste").output().expect("pbpaste");
        let pasted = String::from_utf8_lossy(&output.stdout);
        assert_eq!(pasted, initial_text);

        let _ = std::fs::remove_file(&temp_png);
    }

    #[test]
    #[ignore = "sends a real Cmd+V to the frontmost app and replaces the clipboard"]
    fn test_inject_macos_blocking_with_multiple_images_and_restore() {
        let _guard = lock_live_paste_test();
        use std::io::Write;

        let temp_png1 = std::env::temp_dir().join(format!(
            "bolo_test_img1_{}_{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let temp_png2 = std::env::temp_dir().join(format!(
            "bolo_test_img2_{}_{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4\x00\x00\x00\nIDATx\x9cc\x00\x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
        std::fs::write(&temp_png1, png_bytes).expect("write png1");
        std::fs::write(&temp_png2, png_bytes).expect("write png2");

        // Seed clipboard with known initial content
        let initial_text = format!("initial_user_clipboard_multi_{}", std::process::id());
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .expect("pbcopy");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(initial_text.as_bytes())
            .unwrap();
        child.wait().unwrap();

        // Perform injection with multiple images and restore enabled
        let res = inject_macos_blocking(
            "Hello with multiple screenshots",
            &[temp_png1.clone(), temp_png2.clone()],
            true,
            50,
            &TerminalPasteConfig::default(),
        );
        assert!(
            res.is_ok(),
            "Injection with multiple images failed: {:?}",
            res
        );

        std::thread::sleep(UNSEEN + Duration::from_millis(500));

        let output = Command::new("pbpaste").output().expect("pbpaste");
        let pasted = String::from_utf8_lossy(&output.stdout);
        assert_eq!(pasted, initial_text);

        let _ = std::fs::remove_file(&temp_png1);
        let _ = std::fs::remove_file(&temp_png2);
    }
}
