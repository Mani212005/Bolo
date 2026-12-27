#[cfg(target_os = "linux")]
use crate::config::InjectMethod;
use crate::config::{Config, PillStyle, SttBackend, PIPELINE_SAMPLE_RATE};
use crate::events::{Event, EventHub};
#[cfg(target_os = "macos")]
use crate::inject::macos::MacOsTextInjector;
#[cfg(target_os = "linux")]
use crate::inject::TextInjector;
#[cfg(target_os = "linux")]
use crate::inject::{clipboard::ClipboardInjector, portal::PortalInjector};
use crate::stt::groq::encode_wav_bytes;
use crate::stt::parakeet::{Parakeet, Recording};
use crate::vad::{self, Control, StopReason, Utterance};
use anyhow::Context;
use crossbeam_channel::{Receiver, Sender};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
struct Injectors {
    portal: PortalInjector,
    clipboard: ClipboardInjector,
}

#[cfg(target_os = "macos")]
struct Injectors {
    macos: MacOsTextInjector,
}

impl Injectors {
    #[cfg(target_os = "linux")]
    fn new(cfg: &Config) -> Self {
        Self {
            portal: PortalInjector::new(cfg.inject.type_delay_ms),
            clipboard: ClipboardInjector,
        }
    }

    #[cfg(target_os = "macos")]
    fn new(cfg: &Config) -> Self {
        Self {
            macos: MacOsTextInjector::new(&cfg.inject),
        }
    }

    async fn clipboard_inject(&mut self, text: &str) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        return self.clipboard.inject(text).await;
        #[cfg(target_os = "macos")]
        {
            let text = text.to_owned();
            tokio::task::spawn_blocking(move || {
                if !crate::inject::macos::pbcopy_is_shimmed()
                    && crate::inject::restore::macos_pasteboard::set_string(&text)
                {
                    return anyhow::Ok(());
                }
                let mut child = std::process::Command::new("pbcopy")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    stdin.write_all(text.as_bytes())?;
                }
                let status = child.wait()?;
                anyhow::ensure!(status.success(), "pbcopy exited with {status}");
                anyhow::Ok(())
            })
            .await??;
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Recording,
    Paused,
    Processing,
}

impl Phase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Recording => "recording",
            Phase::Paused => "paused",
            Phase::Processing => "processing",
        }
    }
}

#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) phase: Phase,
    /// Which dictation is running, or ran last: bumped when one starts, so
    /// the first is 1 and 0 means none yet.
    /// Every message of a dictation to the pipeline carries it, so speech of
    /// one dictation never joins another.
    pub(crate) session: u64,
    /// A pause was asked for and the audio thread has not handed over the
    /// speech before it yet. The phase turns Paused only then, so whatever
    /// the paused dictation does next (resume, insert, finish) reaches the
    /// pipeline after that speech.
    pause_pending: bool,
    /// Finish was asked for while that pause was pending.
    finish_after_pause: bool,
    /// Signalled when a pending pause settles.
    pause_settled: Arc<Condvar>,
    /// The latest dictation that gave the pipeline something to deliver
    /// (speech, or text to insert); 0 means none yet.
    gave_pieces: u64,
    /// Control channel into the active endpointer, while recording.
    pub(crate) control_tx: Option<Sender<Control>>,
    /// When the starting toggle arrived, for the toggle→capture metric.
    pub(crate) toggle_t0: Option<Instant>,
    /// Clipboard content at pause time; a change by resume time means the
    /// user copied something to splice into the transcript.
    clip_snapshot: Option<String>,
    /// Most recent finished transcript (or enhanced text); what Alt+I types.
    pub(crate) last_text: Option<String>,
    /// Vision circle gesture detector active for current session
    pub(crate) vision_detector: Option<crate::vision::CircleGestureDetector>,
    /// Directory of current recording session for saving context bundle
    pub(crate) vision_session_dir: Option<PathBuf>,
    /// Chronological context images captured during session
    pub(crate) captured_context_images: Vec<PathBuf>,
    /// The finished captures among them, with their context images.
    pub(crate) captures: Vec<crate::vision::Captured>,
    /// A capture is running (on Linux, its screenshot dialog may be open).
    pub(crate) capture_in_flight: bool,
    /// The screen grabbed when Control went down, while it stays down: the
    /// captures of that hold are cut from it ([`crate::vision::freeze`]).
    pub(crate) frozen: Option<Arc<Frozen>>,
    /// The window the user was speaking into when the recording stopped.
    paste_target: Option<crate::inject::Target>,
    /// Broadcasts phase changes, levels and outcomes to subscribers.
    pub(crate) events: EventHub,
}

impl Shared {
    /// The audio thread is done with a pending pause, whatever came of it.
    fn settle_pause(&mut self) {
        self.pause_pending = false;
        self.finish_after_pause = false;
        self.pause_settled.notify_all();
    }

    /// The only way to change the phase: every change is published, so the
    /// event stream (and the pill drawn from it) never misses a transition.
    pub(crate) fn set_phase(&mut self, phase: Phase) {
        if self.phase != phase {
            self.phase = phase;
            self.events.publish(Event::Phase(phase));
            self.paste_target = crate::inject::target_at(phase);
        }
    }
}

/// A Control-press grab, finished or still running.
pub(crate) type Frozen = crate::vision::freeze::Pending<crate::vision::FrozenFrame>;

/// What the pipeline is asked to do. `session` names the dictation a
/// message belongs to ([`Shared::session`]); a message of a dictation that
/// has already finished is ignored.
pub(crate) enum PipelineMsg {
    /// A finished segment; `audio_id` names its recording and checkpoint.
    Segment {
        session: u64,
        utt: Utterance,
        audio_id: String,
        /// What Parakeet heard of it while it was spoken.
        recording: Option<Recording>,
    },
    Insert {
        session: u64,
        text: String,
    },
    Finalize {
        session: u64,
    },
    /// The audio thread could not go on (`kind` says why, as an outcome):
    /// the dictation ends with what it has.
    Failed {
        session: u64,
        kind: &'static str,
    },
    /// Re-type previously finished text at the current cursor (Alt+I).
    InsertLast(String),
    /// Rewrite the last transcript as a better LLM prompt (Enhance).
    Enhance(String),
}

/// One piece of the transcript being assembled: speech already sent to Groq
/// (transcribing in the background while the user is paused), or text the
/// user copied during a pause.
enum Piece {
    Spoken {
        /// `None`: no words even after the retry.
        handle: tokio::task::JoinHandle<anyhow::Result<Option<crate::stt::Transcript>>>,
        /// Background save of the recording WAV, checked before history append.
        save_handle: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
        audio_id: String,
        duration_s: f64,
    },
    Inserted(String),
}

/// The dictation being assembled: its pieces, and the [`crate::recovery::Draft`]
/// that keeps them on disk until they are in the history.
#[derive(Default)]
struct Session {
    pieces: Vec<Piece>,
    draft: Option<crate::recovery::Draft>,
}

impl Session {
    fn draft(&mut self) -> &mut crate::recovery::Draft {
        self.draft.get_or_insert_with(crate::recovery::Draft::start)
    }

    fn push_inserted(&mut self, text: String) {
        if let Err(e) = self.draft().push_inserted(&text) {
            eprintln!("[recovery] draft save failed: {e}");
        }
        self.pieces.push(Piece::Inserted(text));
    }
}

/// Starts transcribing a finished segment and saving its recording, and adds
/// it to the session (and its draft). Speech stays checkpointed until its WAV
/// is saved.
fn add_segment(
    runtime: &tokio::runtime::Runtime,
    session: &mut Session,
    stt: &Arc<dyn crate::stt::SttProvider>,
    utt: Utterance,
    audio_id: String,
    recording: Option<Recording>,
) {
    eprintln!(
        "[segment] n={} reason={} speech_ms={}",
        session.pieces.len() + 1,
        utt.reason.as_str(),
        utt.speech_ms
    );
    if utt.speech_ms == 0 {
        crate::recovery::discard_checkpoint(&audio_id);
        return;
    }
    let duration_s = utt.speech_ms as f64 / 1000.0;
    if let Err(e) = session.draft().push_spoken(&audio_id, duration_s) {
        eprintln!("[recovery] draft save failed: {e}");
    }
    let heard = recording.and_then(|recording| recording.finish(&utt.samples_16k));
    let wav = match encode_wav_bytes(&utt.samples_16k) {
        Ok(wav) => wav,
        Err(e) => {
            // The checkpoint stays behind for recovery.
            eprintln!("[daemon] wav encode failed audio_id={audio_id}: {e:#}");
            return;
        }
    };
    let wav_len = wav.len();
    let wav_for_disk = wav.clone();
    let audio_id_for_disk = audio_id.clone();
    let stt = Arc::clone(stt);
    // Start STT immediately; persist the WAV concurrently.
    let handle =
        runtime.spawn(async move { crate::stt::transcribe_dictation(&*stt, heard, &wav).await });
    let save_handle = runtime.spawn_blocking(move || {
        match crate::userdata::save_recording_wav(&audio_id_for_disk, &wav_for_disk) {
            Ok(_) => {
                crate::recovery::discard_checkpoint(&audio_id_for_disk);
                Ok(())
            }
            Err(e) => {
                // Logged here too: a failed session may never look at it.
                eprintln!("[wav] save failed audio_id={audio_id_for_disk}: {e}");
                Err(e)
            }
        }
    });
    eprintln!(
        "[wav]     mono=true sample_rate={} bytes={} audio_id={}",
        PIPELINE_SAMPLE_RATE, wav_len, audio_id
    );
    session.pieces.push(Piece::Spoken {
        handle,
        save_handle: Some(save_handle),
        audio_id,
        duration_s,
    });
}

/// Recovers leftover drafts and checkpoints in the background.
fn spawn_recovery(stt: &Arc<dyn crate::stt::SttProvider>) {
    let stt = Arc::clone(stt);
    let spawned = std::thread::Builder::new()
        .name("bolo-recovery".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("[recovery] cannot start: {e}");
                    return;
                }
            };
            let report = runtime.block_on(crate::recovery::recover_pending(&*stt));
            if report.dictations > 0 || report.pending > 0 {
                eprintln!(
                    "[recovery] dictations={} pending={}",
                    report.dictations, report.pending
                );
            }
        });
    if let Err(e) = spawned {
        eprintln!("[recovery] cannot start: {e}");
    }
}

pub fn socket_path() -> PathBuf {
    let dir = crate::userdata::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    dir.join("bolo.sock")
}

fn outcome_event(kind: &'static str, detail: &'static str, chars: Option<usize>) -> Event {
    Event::Outcome {
        kind,
        detail,
        chars,
    }
}

/// Ends a session that has nothing to deliver (no mic, endpointer error):
/// report why, then go idle.
fn end_session(s: &mut Shared, closing: Event) {
    s.events.publish(closing);
    s.set_phase(Phase::Idle);
    s.toggle_t0 = None;
}

/// How long a `pause` command waits for the audio thread to hand over the
/// speech before the pause; the endpointer answers within milliseconds.
const PAUSE_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// The audio thread opened the microphone for a capture: controls reach its
/// endpointer from now on, starting with a pause asked for while it opened.
fn mic_opened(s: &mut Shared, control_tx: Sender<Control>) {
    if s.pause_pending {
        let _ = control_tx.send(Control::Pause);
    }
    s.control_tx = Some(control_tx);
}

/// The audio thread could not capture for dictation `session` (`kind` says
/// why: the microphone did not open, or the endpointer failed). A dictation
/// with nothing to deliver just ends; otherwise the pipeline ends it: the
/// speech it already has is delivered, never left over for the next one.
fn audio_failed(
    shared: &Arc<Mutex<Shared>>,
    pipeline_tx: &Sender<PipelineMsg>,
    session: u64,
    kind: &'static str,
) {
    let mut s = shared.lock().unwrap();
    s.control_tx = None;
    s.settle_pause();
    if s.gave_pieces != session {
        end_session(&mut s, outcome_event(kind, "", None));
        return;
    }
    s.toggle_t0 = None;
    s.set_phase(Phase::Processing);
    let _ = pipeline_tx.send(PipelineMsg::Failed { session, kind });
}

/// Queues `text` for the paused dictation, after the speech it has so far, and
/// shows it among the live words.
fn insert_text(
    s: &mut Shared,
    pipeline_tx: &Sender<PipelineMsg>,
    text: String,
) -> anyhow::Result<()> {
    s.gave_pieces = s.session;
    if let Some(live) = s.events.live() {
        live.paste(&text);
    }
    pipeline_tx
        .send(PipelineMsg::Insert {
            session: s.session,
            text,
        })
        .context("pipeline gone")
}

/// The audio thread hands one endpointer result of dictation `session` to the
/// pipeline, with the `checkpoint` its speech was written to. Says whether
/// capture goes on: a splice keeps the stream.
fn hand_over(
    shared: &Arc<Mutex<Shared>>,
    pipeline_tx: &Sender<PipelineMsg>,
    session: u64,
    result: anyhow::Result<Utterance>,
    checkpoint: crate::recovery::Checkpoint,
    recording: Option<Recording>,
) -> bool {
    let utt = match result {
        Ok(utt) => utt,
        Err(e) => {
            eprintln!("[daemon] endpointer failed: {e:#}");
            audio_failed(shared, pipeline_tx, session, "error");
            return false;
        }
    };
    let audio_id = checkpoint.hand_over();
    if let StopReason::Splice(ref clip_text) = utt.reason {
        let text = clip_text.clone();
        if utt.speech_ms > 0 || !text.trim().is_empty() {
            shared.lock().unwrap().gave_pieces = session;
        }
        // 1. Spoken audio before splice point is sent for background transcription
        if pipeline_tx
            .send(PipelineMsg::Segment {
                session,
                utt,
                audio_id,
                recording,
            })
            .is_err()
        {
            return false;
        }
        // 2. Insert the clipboard text right after the preceding spoken audio
        return text.trim().is_empty()
            || pipeline_tx
                .send(PipelineMsg::Insert { session, text })
                .is_ok();
    }
    if utt.reason == StopReason::Pause {
        // The speech goes first, then the pause is acknowledged: anything
        // the paused dictation does next is queued after it.
        let spoke = utt.speech_ms > 0;
        let _ = pipeline_tx.send(PipelineMsg::Segment {
            session,
            utt,
            audio_id,
            recording,
        });
        let mut s = shared.lock().unwrap();
        if spoke {
            s.gave_pieces = session;
        }
        s.control_tx = None;
        s.toggle_t0 = None;
        if s.finish_after_pause {
            s.set_phase(Phase::Processing);
            let _ = pipeline_tx.send(PipelineMsg::Finalize { session });
        } else {
            s.set_phase(Phase::Paused);
        }
        s.settle_pause();
        return false;
    }
    {
        let mut s = shared.lock().unwrap();
        s.control_tx = None;
        s.toggle_t0 = None;
        s.set_phase(Phase::Processing);
        s.settle_pause();
    }
    let _ = pipeline_tx.send(PipelineMsg::Segment {
        session,
        utt,
        audio_id,
        recording,
    });
    false
}

fn notify(cfg: &Config, body: &str) {
    if !cfg.daemon.notifications {
        return;
    }
    let _ = notify_rust::Notification::new()
        .summary("Bolo")
        .body(body)
        .timeout(notify_rust::Timeout::Milliseconds(2500))
        .show();
}

fn is_disk_full(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT))
}

/// What to say once a dictation is done when a full disk got in its way.
/// `recording_lost`: a recording did not fit. `history_lost`: its History row
/// did not fit. `failed`: the session failed on a full disk before its words
/// were saved.
fn disk_full_message(
    recording_lost: bool,
    history_lost: bool,
    failed: bool,
    in_history: bool,
) -> Option<&'static str> {
    if history_lost {
        Some("Your disk was full, so this dictation was not saved to History. Alt+I types its text again.")
    } else if failed {
        Some("Your disk was full, so this dictation could not be finished. Any of its speech Bolo kept goes to History when Bolo next starts.")
    } else if !recording_lost {
        None
    } else if in_history {
        Some("Your disk was full, so the recording of this dictation was not saved. Your words are in History.")
    } else {
        Some("Your disk was full, so the recording of this dictation was not saved.")
    }
}

/// A banner that only says what the pill already shows ("Listening…",
/// "Paused", "Transcribing…"). It is skipped while a pill is on screen and
/// kept otherwise (plain `cargo build`, Linux, Hidden style), where it is the
/// only live cue besides the chime. Result and error banners use `notify`.
fn notify_state(cfg: &Config, hub: &EventHub, body: &str) {
    if hub.pill_visible() {
        return;
    }
    notify(cfg, body);
}

fn notify_listening(cfg: &Config, hub: &EventHub) {
    if cfg.vision.enabled {
        let capture_hint = if cfg!(target_os = "linux") {
            "tap Ctrl to capture 📸"
        } else {
            "hold Ctrl and circle to capture 📸"
        };
        notify_state(
            cfg,
            hub,
            &format!("Listening… ({capture_hint} · Ctrl+Space stop)"),
        );
    } else {
        notify_state(
            cfg,
            hub,
            "Listening… (Ctrl+Space stop · Opt+V paste · Opt+P pause)",
        );
    }
}

/// The hub of the running daemon, for callers that hold no lock.
fn hub_of(shared: &Arc<Mutex<Shared>>) -> EventHub {
    shared.lock().unwrap().events.clone()
}

/// Result notification with an Enhance action button. GNOME shows the button
/// on the banner; clicking it feeds "enhance" back through our own socket so
/// all state transitions stay on the socket thread. Falls back to a plain
/// notification body if the server ignores actions.
fn notify_result(cfg: &Config, body: &str) {
    if !cfg.daemon.notifications {
        return;
    }
    let notification = notify_rust::Notification::new()
        .summary("Bolo")
        .body(body)
        .action("enhance", "Enhance")
        .timeout(notify_rust::Timeout::Milliseconds(15000))
        .finalize();
    // wait_for_action blocks until click/close/timeout - needs its own thread.
    std::thread::spawn(move || match notification.show() {
        Ok(handle) => handle.wait_for_action(|action| {
            if action == "enhance" {
                if let Ok(mut c) = UnixStream::connect(socket_path()) {
                    let _ = writeln!(c, "enhance");
                    // Read the reply so the daemon's write doesn't hit a
                    // closed pipe (was logging "client error: Broken pipe").
                    let mut reply = String::new();
                    let _ = BufReader::new(c).read_line(&mut reply);
                }
            }
        }),
        Err(e) => eprintln!("[notify] failed: {e}"),
    });
}

fn read_clipboard() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if !crate::inject::macos::pbpaste_is_shimmed() {
            return crate::inject::macos::users_text().filter(|s| !s.trim().is_empty());
        }
        let out = std::process::Command::new("pbpaste").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).to_string();
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("wl-paste").output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).to_string();
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
        if let Ok(out) = std::process::Command::new("xclip")
            .args(["-selection", "clipboard", "-o"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).to_string();
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn copy_selection() {
    #[cfg(target_os = "macos")]
    {
        crate::inject::macos::send_copy_chord();
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "ctrl+c"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}

static VOICE_CLIPBOARD_TRIGGER: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s*\b(paste|insert)\s+(?:the\s+)?(?:clipboard|link|url)\b[.,]?\s*")
            .unwrap()
    });

fn split_voice_clipboard_triggers(text: &str) -> Vec<crate::vocab::TranscriptPiece> {
    if !VOICE_CLIPBOARD_TRIGGER.is_match(text) {
        return vec![crate::vocab::TranscriptPiece::Spoken(text.to_string())];
    }
    split_voice_clipboard_triggers_with(text, read_clipboard().as_deref())
}

/// Splits speech at voice clipboard trigger phrases ("paste clipboard",
/// "insert the link"), inserting the clipboard contents as a pasted piece so
/// it is formatted exactly like a hotkey splice.
pub fn split_voice_clipboard_triggers_with(
    text: &str,
    clip: Option<&str>,
) -> Vec<crate::vocab::TranscriptPiece> {
    use crate::vocab::TranscriptPiece;
    let clip = clip.map(str::trim).filter(|c| !c.is_empty());
    let Some(clip) = clip.filter(|_| VOICE_CLIPBOARD_TRIGGER.is_match(text)) else {
        return vec![TranscriptPiece::Spoken(text.to_string())];
    };
    let mut pieces = Vec::new();
    let mut last = 0;
    for m in VOICE_CLIPBOARD_TRIGGER.find_iter(text) {
        let before = text[last..m.start()].trim();
        if !before.is_empty() {
            pieces.push(TranscriptPiece::Spoken(before.to_string()));
        }
        pieces.push(TranscriptPiece::Inserted(clip.to_string()));
        last = m.end();
    }
    let after = text[last..].trim();
    if !after.is_empty() {
        pieces.push(TranscriptPiece::Spoken(after.to_string()));
    }
    pieces
}

/// Ends the daemon at once. `std::process::exit` also runs whisper.cpp's exit
/// clean-up, which aborts while a model is loaded on Metal: macOS then reports
/// a crash at every quit.
pub fn end_process() -> ! {
    #[cfg(target_os = "macos")]
    crate::inject::macos::give_clipboard_back();
    unsafe { libc::_exit(0) }
}

/// Gives the user's clipboard back when a signal ends Bolo, and then lets it.
#[cfg(target_os = "macos")]
fn give_clipboard_back_on_signals() -> std::io::Result<()> {
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    static TOLD: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn tell(signal: libc::c_int) {
        // Hardly anything else may run inside a signal handler.
        let signal = signal as u8;
        unsafe { libc::write(TOLD.load(Ordering::SeqCst), (&raw const signal).cast(), 1) };
    }

    let (mut told, teller) = UnixStream::pair()?;
    TOLD.store(teller.into_raw_fd(), Ordering::SeqCst);
    std::thread::Builder::new()
        .name("bolo-signals".into())
        .spawn(move || {
            let mut signal = [0];
            if std::io::Read::read_exact(&mut told, &mut signal).is_ok() {
                crate::inject::macos::give_clipboard_back();
                let signal = libc::c_int::from(signal[0]);
                // SAFETY: ends this process the way it would have ended.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::kill(libc::getpid(), signal);
                }
            }
        })?;
    let tell = tell as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: `tell` only writes to a socket that stays open.
        unsafe {
            // Ignored by whoever started Bolo, as `nohup` does: it stays so.
            if libc::signal(signal, tell) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
    Ok(())
}

pub fn run(cfg: Config, config_path: std::path::PathBuf) -> anyhow::Result<()> {
    let path = socket_path();
    // Single instance: if an old daemon is alive, send it quit or take over cleanly
    if let Ok(mut stream) = UnixStream::connect(&path) {
        use std::io::Write;
        let _ = writeln!(stream, "quit");
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    let _ = std::fs::remove_file(&path); // stale socket from a dead daemon
    let listener =
        UnixListener::bind(&path).with_context(|| format!("cannot bind {}", path.display()))?;
    eprintln!("[daemon] listening on {}", path.display());
    #[cfg(target_os = "macos")]
    if let Err(e) = give_clipboard_back_on_signals() {
        eprintln!("[daemon] cannot watch for signals: {e}");
    }

    // Fail fast: missing GROQ_API_KEY (groq) or a first-time model download
    // (whisper) both surface here, before any recording.
    if matches!(cfg.stt.provider, SttBackend::Whisper | SttBackend::Parakeet)
        && !crate::stt::whisper::model_path(&cfg.stt.whisper.model).exists()
    {
        notify(
            &cfg,
            &format!(
                "Downloading whisper model {} (one-time)…",
                cfg.stt.whisper.model
            ),
        );
    }
    let stt = crate::stt::make_provider(&cfg)?;
    if let Some(parakeet) = stt.parakeet().filter(|p| p.is_far_from_ready()) {
        notify(&cfg, &parakeet.note());
    }

    crate::sound::configure(&cfg.daemon);
    crate::sound::init();
    if cfg.vision.enabled {
        std::thread::spawn(crate::vision::prewarm);
    }
    let events = EventHub::spawn(cfg.pill.clone());
    events.attach_live(crate::live::Live::spawn(
        events.clone(),
        crate::live::locate(),
    ));
    if cfg.pill.live_words && cfg.pill.style != PillStyle::Hidden {
        events.ask_live_permission();
    }
    let shared = Arc::new(Mutex::new(Shared {
        events: events.clone(),
        ..Shared::default()
    }));
    let (start_tx, start_rx) = crossbeam_channel::unbounded::<()>();
    let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded::<PipelineMsg>();

    // Audio-owner thread: cpal Stream is !Send, so streams are created and
    // dropped here, one per session/segment.
    {
        let shared = Arc::clone(&shared);
        let pipeline_tx = pipeline_tx.clone();
        let vad_cfg = cfg.vad.clone();
        let events = events.clone();
        let stt = Arc::clone(&stt);
        std::thread::spawn(move || {
            // Created lazily on first recording (keeps idle RSS lean before
            // first use) and reused across all subsequent recordings/splices.
            let mut endpointer_resources: Option<vad::EndpointerResources> = None;
            let mut stt_warmed = false;
            for () in start_rx.iter() {
                if !stt_warmed {
                    stt_warmed = true;
                    let stt_warm = Arc::clone(&stt);
                    std::thread::Builder::new()
                        .name("bolo-stt-warmup".into())
                        .spawn(move || stt_warm.warmup())
                        .ok();
                }
                // The cue is the first thing that happens, in step with the pill:
                // it must not wait for the microphone to open (50-100 ms), and
                // starting it first keeps most of it out of the recording.
                let (pressed, session) = {
                    let s = shared.lock().unwrap();
                    (s.toggle_t0.unwrap_or_else(Instant::now), s.session)
                };
                crate::sound::play_since(crate::sound::Cue::Start, pressed);
                let (audio_tx, audio_rx) = crate::audio::capture_channel();
                let (control_tx, control_rx) = crossbeam_channel::unbounded::<Control>();
                // A dead microphone ends the segment like a stop, keeping what it heard.
                let fault_tx = control_tx.clone();
                let stream_info = crate::audio::start_capture_with_faults(audio_tx, move |why| {
                    let _ = fault_tx.send(Control::Fault(why));
                });
                let (stream, info) = match stream_info {
                    Ok(x) => x,
                    Err(e) => {
                        eprintln!("[daemon] audio start failed: {e:#}");
                        audio_failed(&shared, &pipeline_tx, session, "mic-unavailable");
                        continue;
                    }
                };
                {
                    let mut s = shared.lock().unwrap();
                    mic_opened(&mut s, control_tx);
                    if let Some(t0) = s.toggle_t0 {
                        eprintln!(
                            "[daemon] toggle→capture_ms={} device=\"{}\" rate={}",
                            t0.elapsed().as_millis(),
                            info.device_name,
                            info.sample_rate
                        );
                    }
                }

                if endpointer_resources.is_none() {
                    endpointer_resources = vad::EndpointerResources::new().ok();
                }

                loop {
                    // The segment's speech goes to disk as it is heard, so a
                    // crash mid-dictation leaves it for recovery.
                    let mut checkpoint =
                        crate::recovery::Checkpoint::new(crate::recovery::new_audio_id());
                    let mut recording = stt.parakeet().and_then(Parakeet::listen);
                    let mut on_speech = |samples: &[i16]| {
                        checkpoint.append(samples);
                        if let Some(recording) = &mut recording {
                            recording.hear(samples);
                        }
                    };
                    let result = match endpointer_resources.as_mut() {
                        Some(res) => vad::run_endpointer_with(
                            audio_rx.clone(),
                            control_rx.clone(),
                            &vad_cfg,
                            info.sample_rate,
                            vad_cfg.auto_endpoint,
                            &|chunk, speech| events.hear(chunk, speech),
                            &mut on_speech,
                            res,
                        ),
                        None => vad::run_endpointer(
                            audio_rx.clone(),
                            control_rx.clone(),
                            &vad_cfg,
                            info.sample_rate,
                            vad_cfg.auto_endpoint,
                            &|chunk, speech| events.hear(chunk, speech),
                            &mut on_speech,
                        ),
                    };
                    // A splice keeps the stream: capture goes on seamlessly.
                    if matches!(&result, Ok(utt) if matches!(utt.reason, StopReason::Splice(_))) {
                        if hand_over(
                            &shared,
                            &pipeline_tx,
                            session,
                            result,
                            checkpoint,
                            recording,
                        ) {
                            continue;
                        }
                        break;
                    }
                    drop(stream);
                    hand_over(
                        &shared,
                        &pipeline_tx,
                        session,
                        result,
                        checkpoint,
                        recording,
                    );
                    break;
                }
            }
        });
    }

    // Socket listener thread: tiny line protocol.
    {
        let shared = Arc::clone(&shared);
        let cfg = cfg.clone();
        let start_tx = start_tx.clone();
        let pipeline_tx = pipeline_tx.clone();
        let config_path = config_path.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                if let Err(e) =
                    handle_client(conn, &shared, &start_tx, &pipeline_tx, &cfg, &config_path)
                {
                    // A client hanging up before reading its reply is routine
                    // (hotkey scripts, probes) - not worth an error line.
                    match e.downcast_ref::<std::io::Error>() {
                        Some(io) if io.kind() == std::io::ErrorKind::BrokenPipe => {}
                        _ => eprintln!("[daemon] client error: {e:#}"),
                    }
                }
            }
        });
    }

    // The pill helper subscribes to the socket above, so start it after the listener.
    crate::pill::spawn_supervisor(&events);

    // Hotkey listener: on macOS, this intercepts keystrokes via CGEventTap.
    // On Linux, it's a no-op (hotkeys are handled by GNOME settings).
    // A test daemon (scripts/pill-e2e) sets BOLO_NO_HOTKEYS so it never reacts
    // to the real keyboard alongside the user's own daemon.
    if std::env::var_os("BOLO_NO_HOTKEYS").is_some() {
        eprintln!("[daemon] global hotkeys disabled by BOLO_NO_HOTKEYS");
    } else {
        let listener = crate::hotkey::get_listener();
        let path = path.clone();
        let shared_hotkey = Arc::clone(&shared);
        let vision_enabled = cfg.vision.enabled;
        let hub = events.clone();
        if let Err(e) = listener.start(Box::new(move |cmd| {
            let cursor = hub.live().map(crate::live::Live::cursor);
            let cmd = match cmd {
                "key" => {
                    if let Some(cursor) = cursor {
                        cursor.moved();
                    }
                    return false;
                }
                // Cmd+V while the words are at the cursor: the text goes among
                // them. Anything else on the clipboard is the app's to paste.
                "paste" => {
                    if !cursor.is_some_and(|cursor| cursor.takes_paste())
                        || !crate::inject::restore::clipboard_is_text()
                    {
                        return false;
                    }
                    "quick-splice"
                }
                cmd => cmd,
            };
            forward_hotkey(
                || UnixStream::connect(&path),
                &shared_hotkey,
                vision_enabled,
                cmd,
            )
        })) {
            eprintln!("[daemon] hotkey listener failed: {e}");
        }
    }

    // Settings & History dashboard: local web UI served from inside the daemon.
    {
        let shared = Arc::clone(&shared);
        let cfg = cfg.clone();
        let start_tx = start_tx.clone();
        let pipeline_tx = pipeline_tx.clone();
        let stt = Arc::clone(&stt);
        std::thread::spawn(move || {
            crate::web::serve(config_path, shared, cfg, start_tx, pipeline_tx, stt)
        });
    }

    run_pipeline(pipeline_rx, stt, &cfg, &shared)
}

/// Which dictation the pipeline's pieces belong to.
#[derive(Default)]
struct Sessions {
    /// The dictation the pieces are for.
    current: u64,
    /// The latest dictation that was finished; sessions only grow.
    finished: u64,
}

impl Sessions {
    /// Says whether a message of dictation `id` may join `session`: a
    /// finished dictation takes nothing more, and a new one starts from
    /// none (leftovers of an older one that never finished are dropped, not
    /// mixed in; their draft is left for recovery).
    fn admit(&mut self, id: u64, session: &mut Session, capped: &mut bool) -> bool {
        if id <= self.finished {
            eprintln!("[pipeline] ignored a late message of finished dictation {id}");
            return false;
        }
        if id != self.current {
            let unfinished = std::mem::take(session);
            if !unfinished.pieces.is_empty() {
                eprintln!(
                    "[pipeline] dropped {} piece(s) of unfinished dictation {}",
                    unfinished.pieces.len(),
                    self.current
                );
            }
            if let Some(draft) = unfinished.draft {
                draft.release();
            }
            *capped = false;
            self.current = id;
        }
        true
    }
}

/// Pipeline loop: assemble pieces per session; on finalize, await the
/// background transcriptions in order, join, and inject. Owns the tokio
/// runtime and the (stateful) injectors so the portal session survives
/// across utterances.
fn run_pipeline(
    pipeline_rx: Receiver<PipelineMsg>,
    stt: Arc<dyn crate::stt::SttProvider>,
    cfg: &Config,
    shared: &Arc<Mutex<Shared>>,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let mut injectors = Injectors::new(cfg);
    let mut session = Session::default();
    // The session hit the max-length cap; reported with its outcome.
    let mut capped = false;
    let mut sessions = Sessions::default();

    // Whatever a crash or a failed session left behind goes to the history.
    spawn_recovery(&stt);

    for msg in pipeline_rx.iter() {
        match msg {
            PipelineMsg::Segment {
                session: id,
                utt,
                audio_id,
                recording,
            } => {
                if !sessions.admit(id, &mut session, &mut capped) {
                    continue;
                }
                let reason = utt.reason.clone();
                add_segment(&runtime, &mut session, &stt, utt, audio_id, recording);
                match &reason {
                    StopReason::MaxCap => {
                        capped = true;
                        notify(
                            cfg,
                            &format!(
                                "Max length ({}s) reached - transcribing",
                                cfg.vad.max_utterance_ms / 1000
                            ),
                        );
                    }
                    StopReason::Fault(why) => {
                        eprintln!("[daemon] microphone failed mid-recording: {why}");
                        notify(cfg, "Microphone stopped - transcribing what was recorded");
                    }
                    _ => {}
                }
                if reason != StopReason::Pause && !matches!(reason, StopReason::Splice(_)) {
                    sessions.finished = id;
                    let left_for_recovery = finalize(
                        &runtime,
                        &mut session,
                        &mut injectors,
                        cfg,
                        shared,
                        std::mem::take(&mut capped),
                    );
                    if left_for_recovery {
                        spawn_recovery(&stt);
                    }
                }
            }
            PipelineMsg::Insert { session: id, text } => {
                if !sessions.admit(id, &mut session, &mut capped) {
                    continue;
                }
                eprintln!("[insert]  chars={}", text.chars().count());
                session.push_inserted(text);
            }
            PipelineMsg::Failed { session: id, kind } => {
                if !sessions.admit(id, &mut session, &mut capped) {
                    continue;
                }
                sessions.finished = id;
                if session.pieces.is_empty() {
                    end_session(&mut shared.lock().unwrap(), outcome_event(kind, "", None));
                    continue;
                }
                eprintln!("[daemon] recording ended ({kind}); delivering what was said");
                notify(cfg, "Recording stopped - transcribing what was said");
                let left_for_recovery = finalize(
                    &runtime,
                    &mut session,
                    &mut injectors,
                    cfg,
                    shared,
                    std::mem::take(&mut capped),
                );
                if left_for_recovery {
                    spawn_recovery(&stt);
                }
            }
            PipelineMsg::Finalize { session: id } => {
                if !sessions.admit(id, &mut session, &mut capped) {
                    continue;
                }
                sessions.finished = id;
                let left_for_recovery = finalize(
                    &runtime,
                    &mut session,
                    &mut injectors,
                    cfg,
                    shared,
                    std::mem::take(&mut capped),
                );
                if left_for_recovery {
                    spawn_recovery(&stt);
                }
            }
            PipelineMsg::InsertLast(text) => {
                // Typed at the cursor, wherever that is now.
                let target = crate::inject::target_at(Phase::Processing);
                let outcome =
                    runtime.block_on(inject_text(&text, &mut injectors, cfg, &[], None, target));
                match outcome {
                    Ok(injected) => {
                        let used = injected.method;
                        eprintln!(
                            "[insert-last] method={} chars={}",
                            used,
                            text.chars().count()
                        );
                        if let Some(reason) = injected.interrupted {
                            hub_of(shared).publish(outcome_event(
                                "paste-interrupted",
                                reason,
                                None,
                            ));
                        } else if !matches!(used, "portal" | "paste" | "macos" | "macos-sent") {
                            notify(cfg, "On clipboard - paste with Ctrl+V");
                        }
                    }
                    Err(e) => {
                        eprintln!("[insert-last] failed: {e:#}");
                        notify(cfg, &format!("Insert failed: {e}"));
                    }
                }
            }
            PipelineMsg::Enhance(text) => {
                let active_app = crate::vocab::detect_frontmost_app();
                notify(cfg, "Enhancing…");
                let outcome = runtime.block_on(async {
                    let enhanced = crate::enhance::enhance(&cfg.enhance, &text).await?;
                    injectors.clipboard_inject(&enhanced).await?;
                    anyhow::Ok(enhanced)
                });
                match outcome {
                    Ok(enhanced) => {
                        let saved = crate::userdata::save_history(crate::userdata::HistoryRecord {
                            id: None,
                            kind: "enhanced",
                            text: &enhanced,
                            audio_id: None,
                            duration_s: None,
                            images: None,
                            context: crate::userdata::HistoryContext::from_app(active_app.as_ref()),
                        });
                        if let Err(e) = saved {
                            eprintln!("[history] save failed: {e}");
                            notify(cfg, &format!("Could not save to History ({e})"));
                        }
                        shared.lock().unwrap().last_text = Some(enhanced);
                        notify(cfg, "Enhanced & copied - Alt+I types it at your cursor, Cmd+V (Mac) or Ctrl+V pastes");
                    }
                    Err(e) => {
                        eprintln!("[enhance] failed: {e:#}");
                        notify(cfg, &format!("Enhance failed: {e}"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// How a dictation was injected.
struct Injected {
    /// The method actually used (portal falls back to clipboard).
    method: &'static str,
    /// Set when a multi-piece paste stopped early, with the reason.
    interrupted: Option<&'static str>,
}

impl Injected {
    #[cfg(target_os = "linux")]
    fn new(method: &'static str) -> Self {
        Self {
            method,
            interrupted: None,
        }
    }

    /// What the pill says about a finished injection.
    fn detail(&self) -> &'static str {
        match self.method {
            "portal" => "typed",
            "clipboard" | "clipboard-fallback" => "copied",
            "macos-sent" => "sent",
            _ => "pasted",
        }
    }
}

/// Inject `text` by the configured method (portal falls back to clipboard).
async fn inject_text(
    text: &str,
    injectors: &mut Injectors,
    #[allow(unused)] cfg: &Config,
    images: &[std::path::PathBuf],
    #[allow(unused)] active_app: Option<&crate::vocab::ActiveApp>,
    #[allow(unused)] target: Option<crate::inject::Target>,
) -> anyhow::Result<Injected> {
    #[cfg(target_os = "macos")]
    {
        use crate::inject::macos::PasteOutcome;
        let told = cfg.clone();
        let outcome = injectors
            .macos
            .inject_into(text, images, active_app, target, move || {
                notify(
                    &told,
                    "Bolo could not confirm that your words arrived. If they are missing, Alt+I types them again.",
                );
            })
            .await?;
        if let Some(notice) = outcome.notice() {
            notify(cfg, &notice);
        }
        let (method, interrupted) = match outcome {
            PasteOutcome::Done => ("macos", None),
            PasteOutcome::Sent => ("macos-sent", None),
            PasteOutcome::Interrupted { reason, .. } => ("macos", Some(reason.as_str())),
        };
        Ok(Injected {
            method,
            interrupted,
        })
    }

    #[cfg(target_os = "linux")]
    {
        // Wayland does not say which app is in front, so screenshots go as
        // quoted paths after the text; Claude Code and other CLI agents
        // attach a pasted image path as an image.
        let with_images = crate::inject::append_image_paths(text, images);
        let text = with_images.as_str();
        match cfg.inject.method {
            InjectMethod::Paste => {
                let give_back = crate::inject::give_back::GIVE_BACK_AFTER;
                paste(
                    text,
                    &mut injectors.clipboard,
                    injectors.portal.paste_chord(),
                    cfg.inject.restore_clipboard.then_some(give_back),
                )
                .await
            }
            InjectMethod::Portal => match injectors.portal.inject(text).await {
                Ok(()) => Ok(Injected::new("portal")),
                Err(e) => {
                    eprintln!("[inject] portal failed ({e:#}); falling back to clipboard");
                    injectors.clipboard.inject(text).await?;
                    Ok(Injected::new("clipboard-fallback"))
                }
            },
            InjectMethod::Clipboard => {
                injectors.clipboard.inject(text).await?;
                Ok(Injected::new("clipboard"))
            }
        }
    }
}

/// Pastes `text` through the clipboard and the Ctrl+V `chord`. With
/// `give_back_after`, the user's clipboard comes back that long after Ctrl+V,
/// if the words are still on it.
#[cfg(target_os = "linux")]
async fn paste(
    text: &str,
    clipboard: &mut ClipboardInjector,
    chord: impl std::future::Future<Output = anyhow::Result<()>>,
    give_back_after: Option<Duration>,
) -> anyhow::Result<Injected> {
    use crate::inject::give_back;
    let users = match give_back_after {
        Some(after) => tokio::task::spawn_blocking(give_back::before_words)
            .await?
            .map(|users| (users, after)),
        None => None,
    };
    // Copy first; even if the chord fails the text is one Ctrl+V away.
    if let Err(e) = clipboard.inject(text).await {
        if let Some((users, after)) = users {
            if let Some(earlier) = give_back::words_not_copied(users) {
                give_back::give_back_in(after, earlier);
            }
        }
        return Err(e);
    }
    match chord.await {
        Ok(()) => {
            if let Some((users, after)) = users {
                let id = tokio::task::spawn_blocking(move || give_back::after_words(users)).await?;
                if let Some(id) = id {
                    give_back::give_back_in(after, id);
                }
            }
            Ok(Injected::new("paste"))
        }
        Err(e) => {
            eprintln!("[inject] paste chord failed ({e:#}); text is on the clipboard");
            Ok(Injected::new("clipboard"))
        }
    }
}

/// How long a finished dictation waits for a running capture, such as a
/// Linux screenshot dialog the user has not confirmed yet.
const CAPTURE_WAIT: Duration = Duration::from_secs(30);

/// Waits until no capture is running, at most `limit`.
fn wait_for_capture(shared: &Arc<Mutex<Shared>>, limit: Duration) {
    let started = Instant::now();
    let mut logged = false;
    while shared.lock().unwrap().capture_in_flight && started.elapsed() < limit {
        if !logged {
            eprintln!("[vision] waiting for the screen capture to finish");
            logged = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if started.elapsed() >= limit {
        cancel_capture(shared);
    }
}

fn cancel_capture(shared: &Arc<Mutex<Shared>>) {
    let mut s = shared.lock().unwrap();
    if !s.capture_in_flight {
        return;
    }
    s.capture_in_flight = false;
    let finished: Vec<PathBuf> = s
        .captures
        .iter()
        .map(|capture| capture.image.clone())
        .collect();
    s.captured_context_images
        .retain(|path| finished.iter().any(|done| done == path));
}

/// The screenshots this dictation hands the agent: each crop, plus its
/// full-screen context image when `[vision] context` wants it for `text`.
fn delivered_images(s: &Shared, cfg: &Config, text: &str) -> Vec<PathBuf> {
    crate::vision::delivered_images(
        &s.captured_context_images,
        &s.captures,
        cfg.vision.context,
        text,
    )
}

/// Formats a finished dictation: local checks first, then at most one Jev
/// request for whatever they could not settle, rendered for the frontmost app.
async fn format_dictation(
    pieces: &[crate::vocab::TranscriptPiece],
    breaks_before: &[usize],
    active_app: Option<&crate::vocab::ActiveApp>,
    cfg: &Config,
) -> (String, Vec<usize>) {
    let plan = crate::format::Plan::with_piece_breaks(
        pieces,
        crate::format::Options::from_config(&cfg.formatting),
        breaks_before,
    );
    let style = crate::format::code_style(active_app, &cfg.formatting);
    let target = if cfg.formatting.jev.enabled && plan.needs_jev() {
        cfg.formatting.jev.resolve()
    } else {
        None
    };
    let Some(target) = target else {
        eprintln!("[jev] {} calls=0 style={style:?}", plan.summary());
        crate::format::record(None);
        return plan.render_with_piece_breaks(None, style);
    };
    let app_name = active_app.and_then(|a| a.name.as_deref().or(a.bundle_id.as_deref()));
    let request = plan
        .jev_request(app_name, &target.model)
        .expect("plan.needs_jev() guarantees a request");
    let started = Instant::now();
    let result = crate::jev::evaluate(
        &request,
        &target.api_key,
        cfg.formatting.jev.timeout_ms,
        target.provider,
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    let answers = match result {
        Ok(raw) => {
            let answers = plan.parse_answers(&raw);
            eprintln!(
                "[jev] {} calls=1 latency={latency_ms}ms style={style:?}",
                plan.summary()
            );
            Some(answers)
        }
        Err(_) => {
            eprintln!(
                "[jev] {} calls=1 latency={latency_ms}ms style={style:?} fallback",
                plan.summary()
            );
            None
        }
    };
    crate::format::record(Some((latency_ms, answers.is_some())));
    plan.render_with_piece_breaks(answers.as_ref(), style)
}

struct Transcribed {
    injected: Injected,
    text: String,
}

/// How a dictation ended.
enum Ending {
    /// Nothing was said: no speech to transcribe, or only a sound such as
    /// "[Music]", which is kept in the history but not pasted.
    Silence,
    /// Speech was recorded, but its transcription had no words, not even on
    /// the retry (a lone "," for example). Nothing is pasted; the audio stays
    /// in the recordings folder.
    NotCaught,
    Delivered(Transcribed),
}

/// The event that closes a dictation. `capped` marks a session that hit the
/// max-length limit; its text was still transcribed and pasted.
fn finalize_outcome(result: &anyhow::Result<Ending>, capped: bool) -> Event {
    match result {
        Ok(Ending::Silence) => outcome_event("no-speech", "", None),
        Ok(Ending::NotCaught) => outcome_event("not-caught", "", None),
        Ok(Ending::Delivered(Transcribed { injected, text, .. })) => {
            let chars = Some(text.chars().count());
            if let Some(reason) = injected.interrupted {
                outcome_event("paste-interrupted", reason, chars)
            } else if capped {
                outcome_event("max-length", injected.detail(), chars)
            } else {
                outcome_event("done", injected.detail(), chars)
            }
        }
        Err(_) => outcome_event("error", "", None),
    }
}

/// Transcribes, saves and pastes the session's dictation, then goes idle.
/// The dictation is in the history before it is pasted, so a failed paste
/// loses nothing. Returns whether something was left for
/// [`crate::recovery::recover_pending`] (the session failed before its words
/// were saved).
fn finalize(
    runtime: &tokio::runtime::Runtime,
    session: &mut Session,
    injectors: &mut Injectors,
    cfg: &Config,
    shared: &Arc<Mutex<Shared>>,
    capped: bool,
) -> bool {
    let t_end = Instant::now();
    let n_pieces = session.pieces.len();
    if n_pieces > 0 {
        notify_state(cfg, &hub_of(shared), "Transcribing…");
    }
    let mut draft = session.draft.take();
    // Set once the dictation is in the history.
    let mut saved: Option<Result<(), String>> = None;
    let mut recording_failures: Vec<String> = Vec::new();
    // A recording, or the History row, did not fit on a full disk.
    let mut recording_lost = false;
    let mut history_lost = false;
    // Taken first so they are awaited even when a transcription fails.
    let save_handles: Vec<_> = session
        .pieces
        .iter_mut()
        .filter_map(|piece| match piece {
            Piece::Spoken { save_handle, .. } => save_handle.take(),
            Piece::Inserted(_) => None,
        })
        .collect();
    // notify-rust's blocking show() cannot run inside block_on (it spins up
    // its own runtime), so the async block only returns what to say.
    let outcome: anyhow::Result<Ending> = runtime.block_on(async {
        let transcribed = async {
            let mut resolved_pieces: Vec<crate::vocab::TranscriptPiece> = Vec::new();
            let mut breaks_before = Vec::new();
            let mut last_audio_id: Option<String> = None;
            let mut total_duration_s = 0.0;
            let mut not_caught = false;
            for piece in session.pieces.drain(..) {
                match piece {
                    Piece::Spoken {
                        handle,
                        audio_id,
                        duration_s,
                        ..
                    } => {
                        let heard = handle.await.context("transcription task panicked")??;
                        if let Some(draft) = draft.as_mut() {
                            let text = heard.as_ref().map(|t| t.text.trim()).unwrap_or_default();
                            draft.set_transcript(&audio_id, text);
                        }
                        match heard {
                            Some(transcript) => {
                                let spoken =
                                    split_voice_clipboard_triggers(transcript.text.trim());
                                if last_audio_id.is_some() && !spoken.is_empty() {
                                    breaks_before.push(resolved_pieces.len());
                                }
                                resolved_pieces.extend(spoken);
                                last_audio_id = Some(audio_id);
                                total_duration_s += duration_s;
                            }
                            None => {
                                eprintln!(
                                    "[skip]    no words heard in audio_id={audio_id} (recording kept)"
                                );
                                not_caught = true;
                            }
                        }
                    }
                    Piece::Inserted(text) => {
                        let trimmed = text.trim().to_string();
                        if !trimmed.is_empty() {
                            resolved_pieces
                                .push(crate::vocab::TranscriptPiece::Inserted(trimmed));
                        }
                    }
                }
            }
            anyhow::Ok((
                resolved_pieces,
                breaks_before,
                last_audio_id,
                total_duration_s,
                not_caught,
            ))
        }
        .await;
        // Every recording WAV write is checked before history references it,
        // and before a failed session is left for recovery to read.
        for save_handle in save_handles {
            match save_handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    recording_lost |= is_disk_full(&e);
                    recording_failures.push(e.to_string());
                }
                Err(e) => recording_failures.push(format!("save task failed: {e}")),
            }
        }
        let (resolved_pieces, breaks_before, last_audio_id, total_duration_s, not_caught) =
            transcribed?;
        if resolved_pieces.is_empty() {
            return Ok(if not_caught {
                Ending::NotCaught
            } else {
                Ending::Silence
            });
        }
        if let Some(draft) = draft.as_ref() {
            if let Err(e) = draft.save() {
                eprintln!("[recovery] draft save failed: {e}");
            }
        }
        let only_notes = resolved_pieces.iter().all(|piece| {
            matches!(piece, crate::vocab::TranscriptPiece::Spoken(s) if crate::stt::is_only_notes(s))
        });

        let target = shared.lock().unwrap().paste_target.take();
        let active_app = crate::inject::target_app(target.as_ref());
        let vocabulary = if cfg.vocab.enabled {
            crate::userdata::read_user_vocabulary()
        } else {
            Vec::new()
        };
        let user_terms: Vec<String> = vocabulary.iter().map(|t| t.word.clone()).collect();

        let mut pieces: Vec<crate::vocab::TranscriptPiece> = resolved_pieces
            .into_iter()
            .map(|piece| match piece {
                crate::vocab::TranscriptPiece::Spoken(s) if cfg.vocab.enabled => {
                    let s = crate::vocab::clean_text(&s, active_app.as_ref(), &user_terms);
                    crate::vocab::TranscriptPiece::Spoken(crate::sound_alike::correct(
                        &s,
                        &vocabulary,
                    ))
                }
                other => other,
            })
            .collect();
        crate::vocab::join_around_links(&mut pieces);
        let (text, piece_breaks) =
            format_dictation(&pieces, &breaks_before, active_app.as_ref(), cfg).await;

        eprintln!(
            "[result] chars={} finalize_ms={}",
            text.chars().count(),
            t_end.elapsed().as_millis()
        );

        wait_for_capture(shared, CAPTURE_WAIT);
        let images = delivered_images(&shared.lock().unwrap(), cfg, &text);

        // Saved before it is pasted: a failed paste still leaves the words in
        // the history, and in the draft until the history has them.
        let history_id = last_audio_id
            .clone()
            .or_else(|| draft.as_ref().map(|d| d.id.clone()))
            .unwrap_or_else(crate::recovery::new_audio_id);
        if let Some(draft) = draft.as_mut() {
            if let Err(e) = draft.finish(&text, &history_id) {
                eprintln!("[recovery] draft save failed: {e}");
            }
        }
        let history = crate::userdata::save_history(crate::userdata::HistoryRecord {
            id: Some(&history_id),
            kind: "dictation",
            text: &text,
            audio_id: last_audio_id.as_deref(),
            duration_s: Some(total_duration_s),
            images: if images.is_empty() {
                None
            } else {
                Some(&images)
            },
            context: crate::userdata::HistoryContext {
                piece_breaks: &piece_breaks,
                ..crate::userdata::HistoryContext::from_app(active_app.as_ref())
            },
        });
        if let Err(e) = &history {
            eprintln!("[history] save failed: {e}");
            history_lost = is_disk_full(e);
        }
        saved = Some(history.map_err(|e| e.to_string()));
        if only_notes {
            return Ok(Ending::Silence);
        }
        // Alt+I types it again, even if the paste below fails.
        shared.lock().unwrap().last_text = Some(text.clone());

        if let Some(live) = shared.lock().unwrap().events.live() {
            live.make_way();
        }
        let t_inject = Instant::now();
        let injected =
            inject_text(&text, injectors, cfg, &images, active_app.as_ref(), target).await?;
        let used = injected.method;
        // Safety net: the transcript is always on the clipboard too, so a
        // missed portal paste never means digging through daemon logs. The
        // text was already typed, so a copy failure is non-fatal.
        if used == "portal" {
            match injectors.clipboard_inject(&text).await {
                Ok(()) => eprintln!("[clipboard] copied chars={}", text.chars().count()),
                Err(e) => eprintln!("[clipboard] copy failed (text was typed): {e:#}"),
            }
        }
        eprintln!(
            "[inject]  method={} chars={} inject_ms={} finalize→done_ms={}",
            used,
            text.chars().count(),
            t_inject.elapsed().as_millis(),
            t_end.elapsed().as_millis()
        );
        Ok(Ending::Delivered(Transcribed { injected, text }))
    });
    let closing = finalize_outcome(&outcome, capped);
    if !recording_failures.is_empty() && !recording_lost {
        notify(
            cfg,
            &format!(
                "Could not save the recording: {}",
                recording_failures.join("; ")
            ),
        );
    }
    let in_history = matches!(saved, Some(Ok(())));
    let failed = outcome.is_err() && !in_history;
    let failed_on_full_disk = failed
        && (recording_lost
            || outcome.as_ref().err().is_some_and(|e| {
                e.chain()
                    .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                    .any(is_disk_full)
            }));
    let disk_full_note = disk_full_message(
        recording_lost,
        history_lost,
        failed_on_full_disk,
        in_history,
    );
    if let (Some(Err(e)), false) = (&saved, history_lost) {
        notify(
            cfg,
            &format!(
                "Could not save to History ({e}). The dictation is kept and goes to History when Bolo next starts or after the next failed dictation"
            ),
        );
    }
    match &outcome {
        Ok(Ending::Silence) => {
            eprintln!("[skip] no speech detected");
            notify(cfg, "No speech detected");
        }
        Ok(Ending::NotCaught) => notify(cfg, "Did not catch that, try again"),
        Ok(Ending::Delivered(Transcribed { injected, text, .. })) => {
            let head = match injected.method {
                "paste" => "Pasted + on clipboard",
                "portal" => "Typed + copied - Ctrl+V pastes it elsewhere",
                "macos" if injected.interrupted == Some("clipboard-changed") => "Paste stopped",
                "macos" if injected.interrupted.is_some() => "Copied - Cmd+V pastes it",
                "macos" => "Pasted",
                "macos-sent" => "Sent to the app",
                _ => "On clipboard - paste with Ctrl+V",
            };
            notify_result(cfg, &format!("{head}\n{text}"));
        }
        Err(e) if in_history => {
            eprintln!("[daemon] paste failed after saving: {e:#}");
            notify(
                cfg,
                &format!("Paste failed: {e}. The text is in History; Alt+I types it"),
            );
        }
        Err(e) => {
            eprintln!("[daemon] session failed: {e:#}");
            let what = disk_full_note.unwrap_or(
                "The recording is kept and goes to History when Bolo next starts or after the next failed dictation",
            );
            notify(cfg, &format!("Error: {e}. {what}"));
        }
    }
    if let (Some(note), false) = (disk_full_note, failed) {
        // Said after the result, so it is the banner on top.
        notify(cfg, note);
    }
    // The draft goes once its words are in the history, or when there were
    // none to keep; otherwise recovery picks it up.
    let left_for_recovery = match draft {
        None => false,
        Some(draft) if in_history || matches!(outcome, Ok(Ending::Silence | Ending::NotCaught)) => {
            !draft.complete()
        }
        Some(draft) => {
            draft.release();
            true
        }
    };

    let transcript_text = match &outcome {
        Ok(Ending::Delivered(result)) => result.text.as_str(),
        _ => "",
    };

    let (vision_session_dir, captured_images, session_duration_s) = {
        let mut s = shared.lock().unwrap();
        let duration = s
            .toggle_t0
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let dir = s.vision_session_dir.take();
        let images = delivered_images(&s, cfg, transcript_text);
        s.captured_context_images.clear();
        s.captures.clear();
        s.capture_in_flight = false;
        s.vision_detector = None;
        s.frozen = None;
        (dir, images, duration)
    };

    let has_transcript = !transcript_text.trim().is_empty();
    let has_context = !captured_images.is_empty();

    if crate::vision::is_accidental_session(has_transcript, has_context, session_duration_s) {
        eprintln!("[vision] accidental short recording (<2.5s) discarded");
        if let Some(session_dir) = vision_session_dir {
            let _ = std::fs::remove_dir_all(&session_dir);
        }
    } else if let Some(session_dir) = vision_session_dir {
        match crate::vision::write_context_bundle(&session_dir, transcript_text, &captured_images) {
            Ok(path) => eprintln!("[vision] saved context bundle: {}", path.display()),
            Err(e) => eprintln!("[vision] failed writing context bundle: {e:#}"),
        }
        let sessions_dir = crate::userdata::sessions_dir();
        if let Ok(removed) = crate::vision::prune_sessions(
            &sessions_dir,
            crate::vision::DEFAULT_MAX_AGE_SECS,
            crate::vision::DEFAULT_MAX_BYTES,
        ) {
            if removed > 0 {
                eprintln!("[vision] pruned {} old session folder(s)", removed);
            }
        }
    }

    let mut s = shared.lock().unwrap();
    // The outcome comes first so a renderer shows the result before it goes idle.
    s.events.publish(closing);
    s.set_phase(Phase::Idle);
    s.clip_snapshot = None;
    left_for_recovery
}

/// What a capture request did.
#[derive(Debug, PartialEq, Eq)]
enum CaptureStart {
    Started,
    /// The recording session has already ended.
    NotRecording,
    /// No recording session to save into.
    NoSession,
    /// One capture at a time: a second tap while the Linux screenshot
    /// dialog is open must not stack another dialog.
    Busy,
}

/// How long a hotkey command's reply is awaited: the macOS event tap must
/// not stall, and past this the tap acts as if the daemon declined.
const HOTKEY_REPLY_TIMEOUT: Duration = Duration::from_millis(250);

/// How long `freeze` waits for the grab before it says the screen is not
/// frozen: under [`HOTKEY_REPLY_TIMEOUT`], so the tap still gets the reply.
const FREEZE_CONFIRM: Duration = Duration::from_millis(150);

/// How long a finished circle waits for the grab of its Control press before
/// it captures live. Longer than [`FREEZE_CONFIRM`]: a slow grab still holds
/// the hover the user pointed at, only a stuck one is given up.
const FROZEN_FRAME_WAIT: Duration = Duration::from_millis(500);

/// Sends one hotkey-listener command to the daemon's socket (opened by
/// `connect`) and says whether Bolo acted on it. The listener drops the
/// pointer moves of a Control hold only on what this says, so it must never
/// say yes unless the daemon did:
/// - `freeze`: only when the daemon replied that the screen is frozen;
/// - `mouse`: whether the hold is still on (recording, screen frozen);
/// - the rest: whether the command was delivered.
///
/// Commands of the screen capture are not sent when capture is off or the
/// daemon is not recording.
fn forward_hotkey(
    connect: impl FnOnce() -> std::io::Result<UnixStream>,
    shared: &Mutex<Shared>,
    vision_enabled: bool,
    cmd: &str,
) -> bool {
    let is_freeze = cmd.starts_with("freeze ");
    let is_mouse = cmd.starts_with("mouse ");
    let mut still_frozen = true;
    if is_mouse || is_freeze || cmd == "thaw" || cmd == "capture" {
        if !vision_enabled {
            return false;
        }
        // A busy daemon (`try_lock` fails) is not a verdict: the daemon
        // decides `freeze` itself, and a hold already confirmed goes on.
        if let Ok(s) = shared.try_lock() {
            if s.phase != Phase::Recording {
                return false;
            }
            still_frozen = s.frozen.is_some();
        }
    }
    let Ok(mut conn) = connect() else {
        return false;
    };
    if writeln!(conn, "{cmd}").is_err() {
        return false;
    }
    if is_freeze {
        let mut reply = String::new();
        return conn.set_read_timeout(Some(HOTKEY_REPLY_TIMEOUT)).is_ok()
            && BufReader::new(conn).read_line(&mut reply).is_ok()
            && reply.trim() == "ok frozen";
    }
    // The reply is not awaited: the macOS event tap must not block.
    !is_mouse || still_frozen
}

/// Control went down: while dictating with screen capture on, grabs the
/// screen now (with `grab`, on its own thread) for the captures made before
/// it comes up. Says whether the screen is frozen: the grab finished and
/// got the frame, within `confirm`. A grab that fails or is slower still
/// leaves the captures of this hold to wait for it, or fall back to live.
fn freeze(
    shared: &Arc<Mutex<Shared>>,
    cfg: &Config,
    grab: impl FnOnce() -> Option<crate::vision::FrozenFrame> + Send + 'static,
    confirm: Duration,
) -> bool {
    let mut s = shared.lock().unwrap();
    if !cfg.vision.enabled || s.phase != Phase::Recording || s.vision_session_dir.is_none() {
        return false;
    }
    let pressed = Instant::now();
    let pending = Frozen::start(move || {
        let frame = grab();
        match frame {
            Some(_) => eprintln!(
                "[vision] froze the screen at the Control press in {} ms",
                pressed.elapsed().as_millis()
            ),
            None => eprintln!("[vision] could not freeze the screen; capturing live"),
        }
        frame
    });
    s.frozen = Some(Arc::clone(&pending));
    // A new hold may circle the spot the last one did.
    if let Some(detector) = s.vision_detector.as_mut() {
        detector.reset();
    }
    drop(s);
    pending.wait_within(confirm).is_some()
}

/// Captures what the user points at (`pointer`, or the current pointer)
/// into the recording session, on its own thread because the Linux portal
/// waits for the user to select the area.
fn start_capture(
    shared: &Arc<Mutex<Shared>>,
    cfg: &Config,
    pointer: Option<(f64, f64)>,
) -> CaptureStart {
    let (session_dir, img_path, frozen) = {
        let mut s = shared.lock().unwrap();
        if s.phase != Phase::Recording {
            return CaptureStart::NotRecording;
        }
        let Some(session_dir) = s.vision_session_dir.clone() else {
            return CaptureStart::NoSession;
        };
        if s.capture_in_flight {
            return CaptureStart::Busy;
        }
        s.capture_in_flight = true;
        let count = s.captured_context_images.len() + 1;
        let img_path = session_dir.join(format!("context-{count}.png"));
        s.captured_context_images.push(img_path.clone());
        (session_dir, img_path, s.frozen.clone())
    };
    let shared = Arc::clone(shared);
    let cfg = cfg.clone();
    let trigger = Instant::now();
    std::thread::spawn(move || {
        let budget = cfg.vision.resolution.budget();
        // The cue plays the moment the screen has been grabbed; a failed
        // capture stays silent, so a cue always means "it worked".
        let on_captured = || {
            eprintln!(
                "[vision] trigger->frame_ms={}",
                trigger.elapsed().as_millis()
            );
            crate::sound::play_since(crate::sound::Cue::Capture, trigger);
        };
        // The frame of the Control press that began this hold, waiting for
        // its grab when the circle beat it.
        let frozen = frozen.and_then(|f| f.wait_within(FROZEN_FRAME_WAIT));
        let result = crate::vision::capture_screen(
            pointer,
            frozen.as_deref(),
            &img_path,
            budget,
            cfg.vision.context,
            &on_captured,
        );
        if finish_capture(&shared, &session_dir, &img_path, result) {
            notify(&cfg, "Screen context captured 📸");
        } else if let Some(problem) = crate::vision::permission_problem() {
            notify(&cfg, problem);
        }
    });
    CaptureStart::Started
}

fn finish_capture(
    shared: &Arc<Mutex<Shared>>,
    session_dir: &std::path::Path,
    img_path: &std::path::Path,
    result: anyhow::Result<crate::vision::Captured>,
) -> bool {
    let mut s = shared.lock().unwrap();
    let same_session = s.vision_session_dir.as_deref() == Some(session_dir);
    let still_pending = s
        .captured_context_images
        .iter()
        .any(|path| path == img_path);
    if !same_session || !still_pending {
        drop(s);
        discard_capture_files(img_path);
        if !same_session {
            let _ = std::fs::remove_dir(session_dir);
        }
        return false;
    }
    s.capture_in_flight = false;
    match result {
        Ok(captured) => {
            eprintln!("[vision] captured context image: {}", img_path.display());
            s.captures.push(captured);
            true
        }
        Err(e) => {
            s.captured_context_images.retain(|p| p != img_path);
            eprintln!("[vision] screen capture failed: {e:#}");
            drop(s);
            discard_capture_files(img_path);
            false
        }
    }
}

fn discard_capture_files(img_path: &std::path::Path) {
    let _ = std::fs::remove_file(img_path);
    let _ = std::fs::remove_file(crate::vision::context_image_path(img_path));
}

/// What a toggle did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Toggle {
    /// Idle: recording started.
    Started,
    /// Recording: stop requested, the audio thread finishes the segment.
    Stopping,
    /// Recording, within 800 ms of the start: ignored.
    Debounced,
    /// Paused, or a pause still settling: the dictation so far is being
    /// transcribed.
    Finishing,
    /// Already transcribing.
    Busy,
}

/// The single start/stop path shared by the hotkey, `bolo toggle`, the
/// dashboard and the pill.
pub(crate) fn toggle(
    shared: &Arc<Mutex<Shared>>,
    start_tx: &Sender<()>,
    pipeline_tx: &Sender<PipelineMsg>,
    cfg: &Config,
) -> anyhow::Result<Toggle> {
    let mut s = shared.lock().unwrap();
    Ok(match s.phase {
        Phase::Idle => {
            s.session += 1;
            s.set_phase(Phase::Recording);
            s.toggle_t0 = Some(Instant::now());
            if cfg.vision.enabled {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let session_dir = crate::userdata::sessions_dir().join(format!("session_{now_ms}"));
                s.vision_session_dir =
                    match crate::userdata::create_private_session_dir(&session_dir) {
                        Ok(()) => {
                            s.vision_detector = Some(crate::vision::CircleGestureDetector::new(
                                cfg.vision.min_angle_degrees,
                            ));
                            Some(session_dir)
                        }
                        Err(e) => {
                            eprintln!(
                                "[vision] failed to create session dir {}: {e:#}",
                                session_dir.display()
                            );
                            s.vision_detector = None;
                            None
                        }
                    };
                s.captured_context_images.clear();
                s.captures.clear();
            }
            drop(s);
            start_tx.send(()).context("audio thread gone")?;
            Toggle::Started
        }
        Phase::Recording if s.pause_pending => {
            // The speech before the pause is still being handed over: the
            // dictation finishes right after it.
            s.finish_after_pause = true;
            Toggle::Finishing
        }
        Phase::Recording => {
            // Debounce: ignore accidental rapid double-tap within 800ms of start
            if s.toggle_t0.is_some_and(|t0| t0.elapsed().as_millis() < 800) {
                return Ok(Toggle::Debounced);
            }
            if let Some(tx) = s.control_tx.as_ref() {
                let _ = tx.send(Control::ForceStop);
            }
            Toggle::Stopping
        }
        Phase::Paused => {
            s.set_phase(Phase::Processing);
            pipeline_tx
                .send(PipelineMsg::Finalize { session: s.session })
                .context("pipeline gone")?;
            Toggle::Finishing
        }
        Phase::Processing => Toggle::Busy,
    })
}

/// `pill-style small|large|hidden`, `pill-idle` and `pill-words on|off`: save to config.toml
/// and tell the pill, which applies it live.
fn pill_command(cmd: &str, shared: &Arc<Mutex<Shared>>, config_path: &Path) -> String {
    let mut words = cmd.split_whitespace();
    let name = words.next().unwrap_or_default();
    let arg = words.next();
    let change = match crate::pill::change(name, arg) {
        Ok(change) => change,
        Err(usage) => return format!("err {usage}"),
    };
    match crate::pill::save_settings(config_path, &hub_of(shared), &change) {
        Ok(pill) if change.live_words.is_some() => {
            format!("ok words {}", if pill.live_words { "on" } else { "off" })
        }
        Ok(pill) => format!(
            "ok pill {} idle {}",
            pill.style.as_str(),
            if pill.show_when_idle { "on" } else { "off" }
        ),
        Err(e) => format!("err cannot save pill settings: {e:#}"),
    }
}

fn handle_client(
    conn: UnixStream,
    shared: &Arc<Mutex<Shared>>,
    start_tx: &Sender<()>,
    pipeline_tx: &Sender<PipelineMsg>,
    cfg: &Config,
    config_path: &Path,
) -> anyhow::Result<()> {
    handle_client_with(
        conn,
        shared,
        start_tx,
        pipeline_tx,
        cfg,
        config_path,
        crate::vision::freeze_screen,
    )
}

/// How the `freeze` command grabs the display under a pointer.
type Grab = fn((f64, f64)) -> Option<crate::vision::FrozenFrame>;

/// [`handle_client`] with the screen grab chosen, so tests need no display.
fn handle_client_with(
    conn: UnixStream,
    shared: &Arc<Mutex<Shared>>,
    start_tx: &Sender<()>,
    pipeline_tx: &Sender<PipelineMsg>,
    cfg: &Config,
    config_path: &Path,
    grab: Grab,
) -> anyhow::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut conn = conn;
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(()); // connection probe (e.g. single-instance check), no command
    }
    let reply = match line.trim() {
        "toggle" => match toggle(shared, start_tx, pipeline_tx, cfg)? {
            Toggle::Started => {
                notify_listening(cfg, &hub_of(shared));
                "ok recording".to_string()
            }
            Toggle::Stopping => "ok stopping".to_string(),
            // A second toggle right after the first is an accidental double tap.
            Toggle::Debounced => return Ok(()),
            Toggle::Finishing => "ok finishing".to_string(),
            Toggle::Busy => "busy processing".to_string(),
        },
        cmd if cmd.starts_with("mouse ") => {
            let mut s = shared.lock().unwrap();
            if s.phase == Phase::Recording && cfg.vision.enabled {
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                if parts.len() >= 3 {
                    if let (Ok(x), Ok(y)) = (parts[1].parse::<f64>(), parts[2].parse::<f64>()) {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs_f64())
                            .unwrap_or(0.0);
                        let detected = s
                            .vision_detector
                            .as_mut()
                            .and_then(|detector| detector.add((x, y), now_secs));

                        if let Some(gesture) = detected {
                            drop(s);
                            start_capture(shared, cfg, Some(gesture.center));
                            return Ok(());
                        }
                    }
                }
            }
            "ok".to_string()
        }
        cmd if cmd == "freeze" || cmd.starts_with("freeze ") => {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            match (
                parts.get(1).and_then(|x| x.parse::<f64>().ok()),
                parts.get(2).and_then(|y| y.parse::<f64>().ok()),
            ) {
                (Some(x), Some(y)) => {
                    let pointer = (x, y);
                    if freeze(shared, cfg, move || grab(pointer), FREEZE_CONFIRM) {
                        "ok frozen".to_string()
                    } else {
                        "ok".to_string()
                    }
                }
                _ => "err usage: freeze X Y".to_string(),
            }
        }
        "thaw" => {
            shared.lock().unwrap().frozen = None;
            "ok".to_string()
        }
        "capture" => {
            let recording = shared.lock().unwrap().phase == Phase::Recording;
            if !cfg.vision.enabled {
                "err screen capture is off ([vision] enabled = false)".to_string()
            } else if !recording {
                "err not recording".to_string()
            } else {
                match start_capture(shared, cfg, None) {
                    CaptureStart::Started => "ok capturing".to_string(),
                    CaptureStart::NotRecording => "err not recording".to_string(),
                    CaptureStart::Busy => "busy capturing".to_string(),
                    CaptureStart::NoSession => "err no capture session".to_string(),
                }
            }
        }
        "pause" => {
            let mut s = shared.lock().unwrap();
            let phase = s.phase;
            match phase {
                Phase::Recording => {
                    if !s.pause_pending {
                        s.pause_pending = true;
                        s.clip_snapshot = read_clipboard();
                        // While the microphone opens there is no endpointer
                        // yet; it gets the pause once it is there.
                        if let Some(tx) = s.control_tx.as_ref() {
                            let _ = tx.send(Control::Pause);
                        }
                    }
                    // Paused once the audio thread has handed over the
                    // speech before the pause.
                    let settled = Arc::clone(&s.pause_settled);
                    let (s, _) = settled
                        .wait_timeout_while(s, PAUSE_SETTLE_TIMEOUT, |s| s.pause_pending)
                        .unwrap();
                    match s.phase {
                        Phase::Paused => {
                            let hub = s.events.clone();
                            drop(s);
                            notify_state(
                                cfg,
                                &hub,
                                "Paused - Alt+I insert clipboard · Alt+P resume · Ctrl+Space finish",
                            );
                            "ok paused".to_string()
                        }
                        Phase::Recording => "ok pausing".to_string(),
                        phase => format!("err not recording (phase: {})", phase.as_str()),
                    }
                }
                Phase::Paused => {
                    let snapshot = s.clip_snapshot.take();
                    if let Some(text) = read_clipboard() {
                        if !text.trim().is_empty() && snapshot.as_ref() != Some(&text) {
                            let n = text.chars().count();
                            insert_text(&mut s, pipeline_tx, text)?;
                            notify(cfg, &format!("Inserted {n} chars from clipboard"));
                        }
                    }
                    s.set_phase(Phase::Recording);
                    s.toggle_t0 = Some(Instant::now());
                    let hub = s.events.clone();
                    drop(s);
                    start_tx.send(()).context("audio thread gone")?;
                    notify_listening(cfg, &hub);
                    "ok recording".to_string()
                }
                phase => format!("err not recording (phase: {})", phase.as_str()),
            }
        }
        "insert-last" => {
            let mut s = shared.lock().unwrap();
            match (s.phase, s.last_text.clone()) {
                (Phase::Idle, Some(text)) => {
                    drop(s);
                    pipeline_tx
                        .send(PipelineMsg::InsertLast(text))
                        .context("pipeline gone")?;
                    "ok inserting".to_string()
                }
                (Phase::Idle, None) => "err nothing to insert yet".to_string(),
                // While paused, Alt+I means "splice the current clipboard
                // into the transcript" - no matter when it was copied (covers
                // content copied before the dictation even started).
                (Phase::Paused, _) => match read_clipboard() {
                    Some(text) if !text.trim().is_empty() => {
                        let n = text.chars().count();
                        // Remember it so the Alt+P resume's changed-clipboard
                        // check doesn't insert the same text twice.
                        s.clip_snapshot = Some(text.clone());
                        // Sent while still paused, so it lands before a finish.
                        insert_text(&mut s, pipeline_tx, text)?;
                        drop(s);
                        notify(cfg, &format!("Inserted {n} chars from clipboard"));
                        "ok inserted".to_string()
                    }
                    _ => "err clipboard empty".to_string(),
                },
                (phase, _) => format!("busy {}", phase.as_str()),
            }
        }
        "quick-splice" => {
            let mut s = shared.lock().unwrap();
            match s.phase {
                Phase::Recording => {
                    if let Some(text) = read_clipboard() {
                        let n = text.chars().count();
                        if let Some(live) = s.events.live() {
                            live.paste(&text);
                        }
                        if let Some(tx) = s.control_tx.as_ref() {
                            let _ = tx.send(Control::CutSegment(text));
                        }
                        notify(cfg, &format!("Spliced {n} chars from clipboard"));
                        "ok spliced".to_string()
                    } else {
                        "err clipboard empty".to_string()
                    }
                }
                Phase::Paused => {
                    if let Some(text) = read_clipboard() {
                        let n = text.chars().count();
                        // Resuming must not insert it a second time.
                        s.clip_snapshot = Some(text.clone());
                        insert_text(&mut s, pipeline_tx, text)?;
                        drop(s);
                        notify(cfg, &format!("Inserted {n} chars from clipboard"));
                        "ok inserted".to_string()
                    } else {
                        "err clipboard empty".to_string()
                    }
                }
                phase => format!("err not recording (phase: {})", phase.as_str()),
            }
        }
        "copy-splice" => {
            let s = shared.lock().unwrap();
            match s.phase {
                Phase::Recording => {
                    copy_selection();
                    if let Some(text) = read_clipboard() {
                        let n = text.chars().count();
                        if let Some(live) = s.events.live() {
                            live.paste(&text);
                        }
                        if let Some(tx) = s.control_tx.as_ref() {
                            let _ = tx.send(Control::CutSegment(text));
                        }
                        notify(cfg, &format!("Copied & spliced {n} chars"));
                        "ok copied and spliced".to_string()
                    } else {
                        "err clipboard empty".to_string()
                    }
                }
                phase => format!("err not recording (phase: {})", phase.as_str()),
            }
        }
        // The pill saw a click or a scroll while it drew words at the cursor.
        "moved" => {
            if let Some(live) = shared.lock().unwrap().events.live() {
                live.cursor().moved();
            }
            "ok".to_string()
        }
        "enhance" => {
            let s = shared.lock().unwrap();
            match (s.phase, s.last_text.clone()) {
                (Phase::Idle, Some(text)) => {
                    drop(s);
                    pipeline_tx
                        .send(PipelineMsg::Enhance(text))
                        .context("pipeline gone")?;
                    "ok enhancing".to_string()
                }
                (Phase::Idle, None) => "err nothing to enhance yet".to_string(),
                (phase, _) => format!("busy {}", phase.as_str()),
            }
        }
        "status" => shared.lock().unwrap().phase.as_str().to_string(),
        // `subscribe pill` is the on-screen renderer, which the daemon counts to
        // know its own state banners are redundant.
        subscription @ ("subscribe" | "subscribe pill") => {
            // The hub owns the connection from here; this thread must not
            // block, because it serves every other command.
            let hub = hub_of(shared);
            if subscription == "subscribe pill" {
                hub.subscribe_pill(conn);
            } else {
                hub.subscribe(conn);
            }
            return Ok(());
        }
        cmd if ["pill-style", "pill-idle", "pill-words"]
            .iter()
            .any(|c| cmd.starts_with(c)) =>
        {
            pill_command(cmd, shared, config_path)
        }
        "quit" => {
            crate::pill::stop();
            let hub = hub_of(shared);
            if let Some(live) = hub.live() {
                live.cursor().quit();
            }
            let _ = writeln!(conn, "ok bye");
            let _ = std::fs::remove_file(socket_path());
            #[cfg(target_os = "linux")]
            crate::inject::give_back::give_back_now();
            eprintln!("[daemon] quit requested, exiting");
            end_process();
        }
        other => format!("err unknown command {other:?}"),
    };
    writeln!(conn, "{reply}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PillConfig;
    use crate::vocab::TranscriptPiece;
    use std::time::Duration;

    #[test]
    fn voice_trigger_inserts_clipboard_as_a_pasted_piece() {
        let text = "Here is the function paste clipboard please review it.";
        let clip = "def calculate_sum(a, b):\n    return a + b";
        assert_eq!(
            split_voice_clipboard_triggers_with(text, Some(clip)),
            vec![
                TranscriptPiece::Spoken("Here is the function".to_string()),
                TranscriptPiece::Inserted(clip.to_string()),
                TranscriptPiece::Spoken("please review it.".to_string()),
            ]
        );
    }

    #[test]
    fn voice_trigger_keeps_dollar_signs_and_needs_a_clipboard() {
        let text = "Check this script: paste clipboard and run it.";
        let clip = "#!/bin/bash\nexport PATH=\"$HOME/bin:$PATH\"\necho $1";
        let pieces = split_voice_clipboard_triggers_with(text, Some(clip));
        assert_eq!(pieces[1], TranscriptPiece::Inserted(clip.to_string()));
        assert_eq!(
            split_voice_clipboard_triggers_with(text, None),
            vec![TranscriptPiece::Spoken(text.to_string())]
        );
    }

    use crate::events::testing::{next, subscribe};
    use serde_json::json;

    #[test]
    fn a_full_disk_is_said_plainly_once_the_dictation_is_done() {
        assert!(is_disk_full(&std::io::Error::from_raw_os_error(
            libc::ENOSPC
        )));
        assert!(!is_disk_full(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        let says = |recording_lost, history_lost, failed, in_history| {
            disk_full_message(recording_lost, history_lost, failed, in_history)
        };
        // Every recording saved and the words are in History: nothing was lost.
        assert_eq!(says(false, false, false, true), None);
        assert_eq!(says(false, false, false, false), None);
        assert_eq!(
            says(true, false, false, true),
            Some("Your disk was full, so the recording of this dictation was not saved. Your words are in History.")
        );
        assert_eq!(
            says(true, false, false, false),
            Some("Your disk was full, so the recording of this dictation was not saved.")
        );
        assert_eq!(
            says(true, true, false, false),
            Some("Your disk was full, so this dictation was not saved to History. Alt+I types its text again.")
        );
        // A session that failed on a full disk claims neither that it was
        // kept nor that it was lost, whether or not its recording fit.
        for recording_lost in [false, true] {
            assert_eq!(
                says(recording_lost, false, true, false),
                Some("Your disk was full, so this dictation could not be finished. Any of its speech Bolo kept goes to History when Bolo next starts.")
            );
        }
    }

    /// Daemon state with a live event hub, as `run` builds it.
    fn daemon_state() -> (Arc<Mutex<Shared>>, EventHub, Config) {
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        // Tests must not pop banners or write capture sessions.
        cfg.daemon.notifications = false;
        cfg.vision.enabled = false;
        let hub = EventHub::spawn(cfg.pill.clone());
        let shared = Arc::new(Mutex::new(Shared {
            events: hub.clone(),
            ..Shared::default()
        }));
        (shared, hub, cfg)
    }

    /// Sends one command line through the real socket handler; returns the reply.
    fn command(
        line: &str,
        shared: &Arc<Mutex<Shared>>,
        start_tx: &Sender<()>,
        pipeline_tx: &Sender<PipelineMsg>,
        cfg: &Config,
    ) -> String {
        command_with_config(
            line,
            shared,
            start_tx,
            pipeline_tx,
            cfg,
            Path::new("config.toml"),
        )
    }

    /// Like `command`, with the config file the socket handler may rewrite.
    fn command_with_config(
        line: &str,
        shared: &Arc<Mutex<Shared>>,
        start_tx: &Sender<()>,
        pipeline_tx: &Sender<PipelineMsg>,
        cfg: &Config,
        config_path: &Path,
    ) -> String {
        let (server, mut client) = UnixStream::pair().unwrap();
        writeln!(client, "{line}").unwrap();
        handle_client(server, shared, start_tx, pipeline_tx, cfg, config_path).unwrap();
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).unwrap();
        reply.trim().to_string()
    }

    #[test]
    fn socket_toggle_from_idle_emits_phase_recording() {
        let (shared, hub, cfg) = daemon_state();
        let events = subscribe(&hub);
        let (start_tx, start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();

        let reply = command("toggle", &shared, &start_tx, &pipeline_tx, &cfg);

        assert_eq!(reply, "ok recording");
        assert_eq!(
            next(&events),
            json!({ "type": "phase", "phase": "recording" })
        );
        assert!(start_rx.try_recv().is_ok(), "audio thread was not started");
    }

    #[test]
    fn control_press_freezes_the_screen_only_while_dictating_with_capture_on() {
        let (shared, _hub, mut cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        let frozen = |shared: &Arc<Mutex<Shared>>| shared.lock().unwrap().frozen.is_some();
        // Capture off, idle, or recording without a session: nothing is grabbed.
        assert_eq!(
            command("freeze 522.0 517.0", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok"
        );
        cfg.vision.enabled = true;
        assert_eq!(
            command("freeze 522.0 517.0", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok"
        );
        shared.lock().unwrap().set_phase(Phase::Recording);
        assert_eq!(
            command("freeze 522.0 517.0", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok"
        );
        assert!(!frozen(&shared));
        assert_eq!(
            command("freeze", &shared, &start_tx, &pipeline_tx, &cfg),
            "err usage: freeze X Y"
        );

        // Dictating with a session: the press grabs once, and the release
        // lets the next press grab afresh.
        shared.lock().unwrap().vision_session_dir =
            Some(std::env::temp_dir().join("bolo-freeze-test"));
        let grabs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&grabs);
        assert!(
            !freeze(
                &shared,
                &cfg,
                move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    None
                },
                Duration::from_secs(5)
            ),
            "a grab that fails is not a frozen screen"
        );
        let pending = shared.lock().unwrap().frozen.clone().expect("frozen");
        assert!(
            pending.wait_within(Duration::from_secs(5)).is_none(),
            "a failed grab leaves a live capture"
        );
        assert_eq!(grabs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            command("thaw", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok"
        );
        assert!(!frozen(&shared));
    }

    #[test]
    fn the_same_spot_can_be_circled_again_in_a_new_hold() {
        let (shared, _hub, mut cfg) = daemon_state();
        cfg.vision.enabled = true;
        {
            let mut s = shared.lock().unwrap();
            s.set_phase(Phase::Recording);
            s.vision_session_dir = Some(std::env::temp_dir().join("bolo-same-spot-test"));
            s.vision_detector = Some(crate::vision::CircleGestureDetector::new(
                cfg.vision.min_angle_degrees,
            ));
        }
        let circled = |start: f64| {
            let mut s = shared.lock().unwrap();
            let detector = s.vision_detector.as_mut().unwrap();
            (0..=48).any(|i| {
                let turn = f64::from(i) / 48.0;
                let angle = turn * std::f64::consts::TAU;
                let point = (400.0 + 60.0 * angle.cos(), 300.0 + 60.0 * angle.sin());
                detector.add(point, start + turn).is_some()
            })
        };
        assert!(circled(0.0));
        assert!(!circled(3.0), "going round on in one hold is one capture");
        freeze(&shared, &cfg, || None, Duration::ZERO);
        assert!(circled(6.0));
    }

    #[cfg(target_os = "macos")]
    mod control_hold {
        use super::*;
        use crate::hotkey::macos::testing::{play, recorded_circle};

        /// The moves of the recorded hold that follow the Control press.
        const HELD_MOVES: usize = 77;

        /// The hotkey listener's side of the daemon socket: each command goes
        /// through the real [`forward_hotkey`] to the real socket handler,
        /// which grabs the screen with `grab`.
        struct Link {
            shared: Arc<Mutex<Shared>>,
            cfg: Config,
            grab: Grab,
            servers: Mutex<Vec<std::thread::JoinHandle<()>>>,
        }

        impl Link {
            fn new(grab: Grab) -> Self {
                let (shared, _hub, mut cfg) = daemon_state();
                cfg.vision.enabled = true;
                {
                    let mut s = shared.lock().unwrap();
                    s.set_phase(Phase::Recording);
                    s.vision_session_dir = Some(std::env::temp_dir().join("bolo-hold-test"));
                }
                Self {
                    shared,
                    cfg,
                    grab,
                    servers: Mutex::default(),
                }
            }

            fn send(&self, cmd: &str) -> bool {
                forward_hotkey(
                    || {
                        let (server, client) = UnixStream::pair()?;
                        let (shared, cfg, grab) =
                            (Arc::clone(&self.shared), self.cfg.clone(), self.grab);
                        self.servers
                            .lock()
                            .unwrap()
                            .push(std::thread::spawn(move || {
                                let (start_tx, _start_rx) = crossbeam_channel::unbounded();
                                let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
                                // The listener may hang up before the reply.
                                let _ = handle_client_with(
                                    server,
                                    &shared,
                                    &start_tx,
                                    &pipeline_tx,
                                    &cfg,
                                    Path::new("config.toml"),
                                    grab,
                                );
                            }));
                        Ok(client)
                    },
                    &self.shared,
                    self.cfg.vision.enabled,
                    cmd,
                )
            }

            /// Waits for every command sent so far to be handled.
            fn settle(&self) {
                let servers: Vec<_> = self.servers.lock().unwrap().drain(..).collect();
                for server in servers {
                    server.join().unwrap();
                }
            }

            /// The recorded hold; how many of its moves the tap kept from the apps.
            fn hold(&self) -> usize {
                let held = play(&recorded_circle(), &|cmd| self.send(cmd), |_| self.settle());
                self.settle();
                held
            }
        }

        fn blank_grab(_: (f64, f64)) -> Option<crate::vision::FrozenFrame> {
            Some(crate::vision::FrozenFrame::blank())
        }

        fn failed_grab(_: (f64, f64)) -> Option<crate::vision::FrozenFrame> {
            None
        }

        #[test]
        fn a_confirmed_freeze_holds_the_moves_back_until_control_comes_up() {
            let link = Link::new(blank_grab);
            assert_eq!(link.hold(), HELD_MOVES);
            assert!(
                link.shared.lock().unwrap().frozen.is_none(),
                "Control up thaws the daemon"
            );
        }

        #[test]
        fn a_daemon_that_declines_holds_nothing_back() {
            let link = Link::new(blank_grab);
            link.shared.lock().unwrap().set_phase(Phase::Idle);
            assert_eq!(link.hold(), 0, "not recording");

            let mut link = Link::new(blank_grab);
            link.cfg.vision.enabled = false;
            assert_eq!(link.hold(), 0, "screen capture off");
            assert!(link.shared.lock().unwrap().frozen.is_none());
        }

        #[test]
        fn no_session_directory_holds_nothing_back() {
            let link = Link::new(blank_grab);
            link.shared.lock().unwrap().vision_session_dir = None;
            assert_eq!(link.hold(), 0);
            assert!(link.shared.lock().unwrap().frozen.is_none());
        }

        #[test]
        fn a_failed_grab_holds_nothing_back() {
            let link = Link::new(failed_grab);
            assert_eq!(link.hold(), 0);
        }

        #[test]
        fn an_unreachable_daemon_holds_nothing_back() {
            let link = Link::new(blank_grab);
            let held = play(
                &recorded_circle(),
                &|cmd| {
                    forward_hotkey(
                        || Err(std::io::ErrorKind::ConnectionRefused.into()),
                        &link.shared,
                        true,
                        cmd,
                    )
                },
                |_| {},
            );
            assert_eq!(held, 0);
        }

        /// Plays the hold while another thread owns the daemon's state from
        /// just before the Control press: the listener cannot tell the phase
        /// and sends the command, which the daemon answers only afterwards.
        fn hold_while_daemon_busy(
            link: &Link,
            busy: impl FnOnce(&mut Shared) + Send + 'static,
        ) -> usize {
            let shared = Arc::clone(&link.shared);
            let mut busy = Some(busy);
            let mut owner = None;
            let held = play(&recorded_circle(), &|cmd| link.send(cmd), |i| match i {
                1 => {
                    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
                    let shared = Arc::clone(&shared);
                    let busy = busy.take().unwrap();
                    owner = Some(std::thread::spawn(move || {
                        let mut s = shared.lock().unwrap();
                        locked_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(300));
                        busy(&mut s);
                    }));
                    locked_rx.recv().unwrap();
                }
                2 => {
                    owner.take().unwrap().join().unwrap();
                    link.settle();
                }
                _ => {}
            });
            link.settle();
            held
        }

        #[test]
        fn a_phase_change_racing_the_press_holds_nothing_back() {
            let link = Link::new(blank_grab);
            let held = hold_while_daemon_busy(&link, |s| s.set_phase(Phase::Processing));
            assert_eq!(held, 0);
        }

        #[test]
        fn a_daemon_too_slow_to_confirm_holds_nothing_back() {
            let link = Link::new(blank_grab);
            let held = hold_while_daemon_busy(&link, |_| {});
            assert_eq!(held, 0, "the reply came after the tap stopped waiting");
        }

        #[test]
        fn stopping_dictation_mid_hold_gives_the_pointer_back() {
            let link = Link::new(blank_grab);
            let events = recorded_circle();
            let stop = events.len() / 2;
            let held = play(&events, &|cmd| link.send(cmd), |i| {
                link.settle();
                if i == stop {
                    // What Ctrl+Space does: the phase leaves Recording at once,
                    // and the session end clears the frozen frame.
                    let mut s = link.shared.lock().unwrap();
                    s.set_phase(Phase::Processing);
                    s.frozen = None;
                }
            });
            let before_stop = events[2..stop].iter().filter(|e| e.1 == 5).count();
            assert!(before_stop > 0 && before_stop < HELD_MOVES);
            assert_eq!(held, before_stop, "no move is held back after the stop");
        }

        #[test]
        fn a_daemon_thawed_mid_hold_gives_the_pointer_back() {
            let link = Link::new(blank_grab);
            let events = recorded_circle();
            let thaw = events.len() / 2;
            let held = play(&events, &|cmd| link.send(cmd), |i| {
                link.settle();
                if i == thaw {
                    link.shared.lock().unwrap().frozen = None;
                }
            });
            assert_eq!(held, events[2..thaw].iter().filter(|e| e.1 == 5).count());
        }
    }

    #[test]
    fn capture_needs_vision_and_a_recording_session() {
        let (shared, _hub, mut cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        assert_eq!(
            command("capture", &shared, &start_tx, &pipeline_tx, &cfg),
            "err screen capture is off ([vision] enabled = false)"
        );
        cfg.vision.enabled = true;
        assert_eq!(
            command("capture", &shared, &start_tx, &pipeline_tx, &cfg),
            "err not recording"
        );
        shared.lock().unwrap().set_phase(Phase::Recording);
        assert_eq!(
            command("capture", &shared, &start_tx, &pipeline_tx, &cfg),
            "err no capture session"
        );
        // A second request while one is running is refused, and nothing
        // is queued for it.
        {
            let mut s = shared.lock().unwrap();
            s.vision_session_dir = Some(std::env::temp_dir().join("bolo-capture-busy-test"));
            s.capture_in_flight = true;
        }
        assert_eq!(
            command("capture", &shared, &start_tx, &pipeline_tx, &cfg),
            "busy capturing"
        );
        assert!(shared.lock().unwrap().captured_context_images.is_empty());
    }

    #[test]
    fn capture_start_rejects_a_finalized_recording_session() {
        let (shared, _hub, cfg) = daemon_state();
        shared.lock().unwrap().vision_session_dir =
            Some(std::env::temp_dir().join("bolo-capture-finalized-test"));
        assert_eq!(
            start_capture(&shared, &cfg, None),
            CaptureStart::NotRecording
        );
        let state = shared.lock().unwrap();
        assert!(!state.capture_in_flight);
        assert!(state.captured_context_images.is_empty());
    }

    #[test]
    fn timed_out_capture_is_discarded_after_finalization() {
        let (shared, _hub, _cfg) = daemon_state();
        let temp_dir =
            std::env::temp_dir().join(format!("bolo_late_capture_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let old_session = temp_dir.join("session_old");
        let new_session = temp_dir.join("session_new");
        std::fs::create_dir_all(&old_session).unwrap();
        std::fs::create_dir_all(&new_session).unwrap();
        let image = old_session.join("context-1.png");
        let context = crate::vision::context_image_path(&image);
        {
            let mut state = shared.lock().unwrap();
            state.vision_session_dir = Some(old_session.clone());
            state.capture_in_flight = true;
            state.captured_context_images.push(image.clone());
        }
        cancel_capture(&shared);
        {
            let mut state = shared.lock().unwrap();
            assert!(!state.capture_in_flight);
            assert!(state.captured_context_images.is_empty());
            state.vision_session_dir = Some(new_session);
        }
        std::fs::write(&image, b"late crop").unwrap();
        std::fs::write(&context, b"late context").unwrap();
        let captured = crate::vision::Captured {
            image: image.clone(),
            context: Some(context.clone()),
            region_fraction: 0.2,
        };
        assert!(!finish_capture(&shared, &old_session, &image, Ok(captured)));
        assert!(!image.exists());
        assert!(!context.exists());
        let state = shared.lock().unwrap();
        assert!(state.captured_context_images.is_empty());
        assert!(state.captures.is_empty());
        assert!(!state.capture_in_flight);
        drop(state);
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    /// One second of synthetic speech (a 220 Hz tone), ended by `reason`.
    fn speech(reason: StopReason) -> Utterance {
        let samples_16k = (0..16_000)
            .map(|n| ((n as f32 * 220.0 * std::f32::consts::TAU / 16_000.0).sin() * 8_000.0) as i16)
            .collect();
        Utterance {
            samples_16k,
            native_samples: 16_000,
            speech_ms: 1_000,
            total_ms: 1_000,
            reason,
        }
    }

    /// A checkpoint for a stand-in segment; nothing is written to it.
    fn checkpoint() -> crate::recovery::Checkpoint {
        crate::recovery::Checkpoint::new(crate::recovery::new_audio_id())
    }

    #[test]
    fn toggle_while_paused_finishes_the_dictation() {
        let (shared, hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
        shared.lock().unwrap().set_phase(Phase::Paused);
        let events = subscribe(&hub);

        assert_eq!(
            command("toggle", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok finishing"
        );
        assert_eq!(
            next(&events),
            json!({ "type": "phase", "phase": "processing" })
        );
        assert!(matches!(
            pipeline_rx.try_recv(),
            Ok(PipelineMsg::Finalize { session: 0 })
        ));
        assert_eq!(
            command("toggle", &shared, &start_tx, &pipeline_tx, &cfg),
            "busy processing"
        );
    }

    #[test]
    fn a_pause_asked_for_while_the_mic_opens_reaches_the_endpointer() {
        let (shared, _hub, _cfg) = daemon_state();
        let (control_tx, control_rx) = crossbeam_channel::unbounded();
        let mut s = shared.lock().unwrap();
        s.set_phase(Phase::Recording);
        s.pause_pending = true;
        mic_opened(&mut s, control_tx);
        assert!(matches!(control_rx.try_recv(), Ok(Control::Pause)));
    }

    #[test]
    fn finish_while_a_pause_is_handed_over_finishes_right_after_its_speech() {
        let (shared, hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
        {
            let mut s = shared.lock().unwrap();
            s.session = 3;
            s.set_phase(Phase::Recording);
            s.pause_pending = true;
        }
        let events = subscribe(&hub);

        assert_eq!(
            command("toggle", &shared, &start_tx, &pipeline_tx, &cfg),
            "ok finishing"
        );
        assert!(!hand_over(
            &shared,
            &pipeline_tx,
            3,
            Ok(speech(StopReason::Pause)),
            checkpoint(),
            None,
        ));

        assert!(matches!(
            pipeline_rx.try_recv(),
            Ok(PipelineMsg::Segment { session: 3, .. })
        ));
        assert!(matches!(
            pipeline_rx.try_recv(),
            Ok(PipelineMsg::Finalize { session: 3 })
        ));
        assert_eq!(
            next(&events),
            json!({ "type": "phase", "phase": "processing" })
        );
        let s = shared.lock().unwrap();
        assert!(!s.pause_pending && !s.finish_after_pause);
    }

    #[test]
    fn toggle_within_800ms_of_the_start_is_ignored() {
        let (shared, _hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        let (control_tx, control_rx) = crossbeam_channel::unbounded();
        {
            let mut s = shared.lock().unwrap();
            s.set_phase(Phase::Recording);
            s.toggle_t0 = Some(Instant::now());
            s.control_tx = Some(control_tx);
        }
        assert_eq!(
            toggle(&shared, &start_tx, &pipeline_tx, &cfg).unwrap(),
            Toggle::Debounced
        );
        assert!(control_rx.try_recv().is_err());

        shared.lock().unwrap().toggle_t0 = Instant::now().checked_sub(Duration::from_secs(1));
        assert_eq!(
            toggle(&shared, &start_tx, &pipeline_tx, &cfg).unwrap(),
            Toggle::Stopping
        );
        assert!(matches!(control_rx.try_recv(), Ok(Control::ForceStop)));
    }

    #[test]
    fn subscribe_command_streams_hello_and_hands_the_connection_to_the_hub() {
        let (shared, _hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        shared.lock().unwrap().set_phase(Phase::Recording);
        let (server, mut client) = UnixStream::pair().unwrap();
        writeln!(client, "subscribe").unwrap();
        handle_client(
            server,
            &shared,
            &start_tx,
            &pipeline_tx,
            &cfg,
            Path::new("config.toml"),
        )
        .unwrap();

        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["v"], 1);
        assert_eq!(hello["phase"], "recording");
    }

    #[test]
    fn finalize_emits_the_outcome_then_idle() {
        let (shared, hub, cfg) = daemon_state();
        shared.lock().unwrap().set_phase(Phase::Processing);
        let events = subscribe(&hub);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut injectors = Injectors::new(&cfg);

        // Nothing was said: no pieces to transcribe.
        finalize(
            &runtime,
            &mut Session::default(),
            &mut injectors,
            &cfg,
            &shared,
            false,
        );

        assert_eq!(
            next(&events),
            json!({ "type": "outcome", "kind": "no-speech", "detail": "" })
        );
        assert_eq!(next(&events), json!({ "type": "phase", "phase": "idle" }));
        assert_eq!(shared.lock().unwrap().phase, Phase::Idle);
    }

    #[test]
    fn a_comma_only_transcript_is_never_pasted() {
        let (shared, hub, cfg) = daemon_state();
        shared.lock().unwrap().set_phase(Phase::Processing);
        let events = subscribe(&hub);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut injectors = Injectors::new(&cfg);
        // Whisper heard 25s of speech as ",", and the retry as " , - ".
        let stt = Arc::new(crate::stt::tests::ScriptedStt::new(vec![
            crate::stt::tests::transcript(","),
            crate::stt::tests::transcript(" , - "),
        ]));
        let task_stt = Arc::clone(&stt);
        let mut session = Session {
            pieces: vec![Piece::Spoken {
                handle: runtime.spawn(async move {
                    crate::stt::transcribe_speech(&*task_stt, Vec::new()).await
                }),
                save_handle: None,
                audio_id: "rec_test".to_string(),
                duration_s: 25.0,
            }],
            draft: None,
        };

        finalize(&runtime, &mut session, &mut injectors, &cfg, &shared, false);

        assert_eq!(
            *stt.calls.lock().unwrap(),
            vec!["transcribe", "retranscribe"]
        );
        // Ends before anything is injected: no "done" outcome, no last text.
        assert_eq!(
            next(&events),
            json!({ "type": "outcome", "kind": "not-caught", "detail": "" })
        );
        assert_eq!(next(&events), json!({ "type": "phase", "phase": "idle" }));
        assert_eq!(shared.lock().unwrap().last_text, None);
    }

    #[test]
    fn finished_dictation_logs_only_metrics_and_saves_speech_breaks() {
        const CHILD: &str = "BOLO_TEST_DICTATION_HISTORY";
        const FIRST: &str = "Café rouge.";
        const SECOND: &str = "Next phrase belongs here.";

        if std::env::var_os(CHILD).is_some() {
            let (shared, _, mut cfg) = daemon_state();
            cfg.daemon.notifications = false;
            cfg.inject.restore_clipboard = false;
            cfg.inject.method = crate::config::InjectMethod::Clipboard;
            cfg.formatting.jev.enabled = false;
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let pieces = [FIRST, SECOND]
                .into_iter()
                .enumerate()
                .map(|(n, words)| Piece::Spoken {
                    handle: runtime
                        .spawn(async move { Ok(Some(crate::stt::tests::transcript(words))) }),
                    save_handle: None,
                    audio_id: format!("rec_{n}"),
                    duration_s: 1.0,
                })
                .collect();
            finalize(
                &runtime,
                &mut Session {
                    pieces,
                    draft: None,
                },
                &mut Injectors::new(&cfg),
                &cfg,
                &shared,
                false,
            );
            return;
        }

        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let home =
            std::env::temp_dir().join(format!("bolo-dictation-history-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let paste = "#!/bin/sh\n/bin/cat > \"$HOME/paste.txt\"\n";
        for (name, script) in [
            ("pbcopy", paste),
            ("wl-copy", paste),
            ("osascript", "#!/bin/sh\nif [ \"$1\" = -l ]; then printf 'org.example.App\\tExample App\\n'; fi\n"),
            ("hyprctl", "#!/bin/sh\nprintf '%s\\n' '{\"class\":\"org.example.App\",\"title\":\"private window title\"}'\n"),
        ] {
            let command = home.join(name);
            std::fs::write(&command, script).unwrap();
            std::fs::set_permissions(command, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::tests::finished_dictation_logs_only_metrics_and_saves_speech_breaks",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", &home)
            .env(
                "PATH",
                std::env::join_paths([home.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .output()
            .unwrap();
        let logs = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{logs}");
        assert!(!logs.contains(FIRST) && !logs.contains(SECOND));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(FIRST));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SECOND));
        let text = format!("{FIRST} {SECOND}");
        let metrics = format!("[result] chars={} finalize_ms=", text.chars().count());
        assert!(logs.contains(&metrics), "{logs}");
        assert_eq!(
            std::fs::read_to_string(home.join("paste.txt")).unwrap(),
            text
        );
        let history = std::fs::read(home.join(".local/share/bolo/history.jsonl")).unwrap();
        let row: serde_json::Value = serde_json::from_slice(&history).unwrap();
        assert_eq!(row["text"], text);
        #[cfg(target_os = "macos")]
        assert_eq!(row["app"], "Example App");
        #[cfg(target_os = "linux")]
        assert_eq!(row["app"], "org.example.App");
        assert_eq!(row["bundle_id"], "org.example.App");
        assert_eq!(row["piece_breaks"], serde_json::json!([FIRST.len() + 1]));
        assert!(!String::from_utf8_lossy(&history).contains("private window title"));
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A finished one-second segment of a synthetic tone.
    fn tone_segment() -> Utterance {
        let samples: Vec<i16> = (0..PIPELINE_SAMPLE_RATE)
            .map(|i| ((i as f32 * 0.09).sin() * 8000.0) as i16)
            .collect();
        Utterance {
            native_samples: samples.len() as u64,
            samples_16k: samples,
            speech_ms: 1000,
            total_ms: 1000,
            reason: StopReason::Force,
        }
    }

    /// Runs `test` again in a child with its own HOME and only `bin` (stubs)
    /// ahead of the system PATH; returns the child's stderr.
    fn run_child(test: &str, child_env: &str, home: &Path) -> String {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("daemon::tests::{test}"), "--nocapture"])
            .env(child_env, "1")
            .env("HOME", home)
            .env(
                "PATH",
                std::env::join_paths([
                    home.join("bin").as_path(),
                    Path::new("/usr/bin"),
                    Path::new("/bin"),
                ])
                .unwrap(),
            )
            .output()
            .unwrap();
        let logs = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{logs}");
        logs
    }

    fn private_home(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("bolo-daemon-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(home.join("bin")).unwrap();
        home
    }

    fn history_rows(home: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(home.join(".local/share/bolo/history.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn recovery_files(home: &Path) -> Vec<String> {
        std::fs::read_dir(home.join(".local/share/bolo/recovery"))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A dictation daemon state that pastes through the clipboard only.
    fn clipboard_daemon() -> (Arc<Mutex<Shared>>, Config) {
        let (shared, _, mut cfg) = daemon_state();
        cfg.inject.method = crate::config::InjectMethod::Clipboard;
        cfg.inject.restore_clipboard = false;
        cfg.formatting.jev.enabled = false;
        (shared, cfg)
    }

    /// Linux pastes against a scratch clipboard: the files `clip.types` and
    /// `clip.data` in HOME, behind wl-copy, wl-paste and xclip shims that log
    /// each run to `calls`. `<tool>.fails` in HOME makes that copier fail.
    #[cfg(target_os = "linux")]
    mod give_back {
        use super::*;

        const WORDS: &str = "Dictated words.";
        const USERS: &[u8] = b"What I copied before.";
        /// The app is busy this long after Ctrl+V before it reads the clipboard.
        const BUSY: Duration = Duration::from_secs(1);
        /// Stands in for `GIVE_BACK_AFTER`, so the tests run in seconds.
        const GIVE_BACK: Duration = Duration::from_secs(4);
        const SETTLED: Duration = Duration::from_secs(5);

        /// Runs test `name` again in a child whose clipboard holds `users` as
        /// `mime`. Says whether this is that child.
        fn in_child(name: &str, mime: &str, users: &[u8]) -> bool {
            const CHILD: &str = "BOLO_TEST_GIVE_BACK";
            if std::env::var_os(CHILD).is_some() {
                return true;
            }
            let home = private_home("give-back");
            let copy = "#!/bin/sh\n\
                echo wl-copy >> \"$HOME/calls\"\n\
                [ -e \"$HOME/wl-copy.fails\" ] && exit 1\n\
                t=\n\
                while [ $# -gt 0 ]; do [ \"$1\" = --type ] && { t=$2; shift; }; shift; done\n\
                /bin/cat > \"$HOME/clip.data\"\n\
                case $t in ''|text/plain*) printf 'text/plain;charset=utf-8\\ntext/plain\\nUTF8_STRING\\n' ;;\n\
                *) printf '%s\\n' \"$t\" ;; esac > \"$HOME/clip.types\"\n";
            let paste = "#!/bin/sh\n\
                echo wl-paste >> \"$HOME/calls\"\n\
                [ -e \"$HOME/wl-paste.fails\" ] && exit 1\n\
                [ -s \"$HOME/clip.types\" ] || exit 1\n\
                [ \"$1\" = --list-types ] && exec /bin/cat \"$HOME/clip.types\"\n\
                [ \"$2\" = --type ] && { grep -qxF \"$3\" \"$HOME/clip.types\" || exit 1; }\n\
                exec /bin/cat \"$HOME/clip.data\"\n";
            // Without -t, xclip offers the text as UTF8_STRING.
            let xclip = "#!/bin/sh\n\
                echo xclip >> \"$HOME/calls\"\n\
                [ -e \"$HOME/xclip.fails\" ] && exit 1\n\
                t=\n\
                while [ $# -gt 0 ]; do case $1 in -o) exit 1 ;; -t) t=$2; shift ;; esac; shift; done\n\
                /bin/cat > \"$HOME/clip.data\"\n\
                printf '%s\\n' \"${t:-UTF8_STRING}\" > \"$HOME/clip.types\"\n";
            for (tool, script) in [("wl-copy", copy), ("wl-paste", paste), ("xclip", xclip)] {
                let path = home.join("bin").join(tool);
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(
                    &path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o700),
                )
                .unwrap();
            }
            std::fs::write(home.join("clip.types"), format!("{mime}\n")).unwrap();
            std::fs::write(home.join("clip.data"), users).unwrap();
            run_child(&format!("give_back::{name}"), CHILD, &home);
            std::fs::remove_dir_all(&home).unwrap();
            false
        }

        fn home() -> PathBuf {
            PathBuf::from(std::env::var_os("HOME").unwrap())
        }

        fn clip(file: &str) -> Vec<u8> {
            std::fs::read(home().join(file)).unwrap()
        }

        /// Makes `tool` fail, or work again.
        fn failing(tool: &str, fails: bool) {
            let marker = home().join(format!("{tool}.fails"));
            if fails {
                std::fs::write(marker, "").unwrap();
            } else {
                std::fs::remove_file(marker).unwrap();
            }
        }

        /// What is on the clipboard now: its first type and its data.
        fn clipboard() -> (String, Vec<u8>) {
            let types = String::from_utf8(clip("clip.types")).unwrap();
            (types.lines().next().unwrap().to_string(), clip("clip.data"))
        }

        /// Pastes `words` into an app that reads the clipboard `busy` after
        /// Ctrl+V, and hands back what the app will paste.
        fn dictate(
            runtime: &tokio::runtime::Runtime,
            words: &str,
            busy: Duration,
        ) -> std::thread::JoinHandle<Vec<u8>> {
            dictate_through(runtime, words, busy, Duration::ZERO)
        }

        /// Like [`dictate`], with a portal that takes `portal` to send Ctrl+V.
        fn dictate_through(
            runtime: &tokio::runtime::Runtime,
            words: &str,
            busy: Duration,
            portal: Duration,
        ) -> std::thread::JoinHandle<Vec<u8>> {
            let mut copier = ClipboardInjector;
            let app = Mutex::new(None);
            // The portal returns once the keys are sent; the app reads later.
            let chord = async {
                let calls = String::from_utf8(clip("calls")).unwrap();
                assert_ne!(
                    calls.lines().last(),
                    Some("wl-paste"),
                    "the clipboard was read between the copy and Ctrl+V"
                );
                *app.lock().unwrap() = Some(std::thread::spawn(move || {
                    std::thread::sleep(busy);
                    clip("clip.data")
                }));
                std::thread::sleep(portal);
                Ok(())
            };
            let injected = runtime
                .block_on(paste(words, &mut copier, chord, Some(GIVE_BACK)))
                .unwrap();
            assert_eq!(injected.method, "paste");
            app.into_inner().unwrap().unwrap()
        }

        fn text(data: &[u8]) -> (String, Vec<u8>) {
            ("text/plain;charset=utf-8".into(), data.to_vec())
        }

        fn a_busy_app_pastes_the_words_then_the_users_copy_comes_back(name: &str, busy: Duration) {
            if !in_child(name, "text/plain;charset=utf-8", USERS) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let app = dictate(&runtime, WORDS, busy);
            assert_eq!(
                app.join().unwrap(),
                WORDS.as_bytes(),
                "the app pasted the old clipboard"
            );
            std::thread::sleep(SETTLED - busy);
            // The exact bytes, with no newline added.
            assert_eq!(clipboard(), text(USERS));
        }

        #[test]
        fn an_app_busy_50_ms_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back() {
            a_busy_app_pastes_the_words_then_the_users_copy_comes_back(
                "an_app_busy_50_ms_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back",
                Duration::from_millis(50),
            );
        }

        #[test]
        fn an_app_busy_1_s_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back() {
            a_busy_app_pastes_the_words_then_the_users_copy_comes_back(
                "an_app_busy_1_s_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back",
                BUSY,
            );
        }

        #[test]
        fn an_app_busy_3_s_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back() {
            a_busy_app_pastes_the_words_then_the_users_copy_comes_back(
                "an_app_busy_3_s_at_ctrl_v_pastes_the_words_then_the_users_copy_comes_back",
                Duration::from_secs(3),
            );
        }

        #[test]
        fn the_same_words_pasted_again_as_the_first_give_back_fires_still_arrive() {
            if !in_child(
                "the_same_words_pasted_again_as_the_first_give_back_fires_still_arrive",
                "text/plain;charset=utf-8",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let first = dictate(&runtime, WORDS, Duration::from_millis(50));
            assert_eq!(first.join().unwrap(), WORDS.as_bytes());
            // The first give-back fires while the second Ctrl+V is going out.
            std::thread::sleep(GIVE_BACK - Duration::from_millis(500));
            let again = dictate_through(&runtime, WORDS, BUSY, Duration::from_secs(1));
            assert_eq!(
                again.join().unwrap(),
                WORDS.as_bytes(),
                "the old clipboard came back in the middle of the paste"
            );
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), text(USERS));
        }

        #[test]
        fn a_failed_copy_keeps_the_earlier_dictation_waiting() {
            if !in_child(
                "a_failed_copy_keeps_the_earlier_dictation_waiting",
                "text/plain;charset=utf-8",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let first = dictate(&runtime, "First words.", Duration::from_millis(50));
            assert_eq!(first.join().unwrap(), b"First words.");
            failing("wl-copy", true);
            failing("xclip", true);
            let mut copier = ClipboardInjector;
            let chord = std::future::ready(Ok(()));
            let second = runtime.block_on(paste(WORDS, &mut copier, chord, Some(GIVE_BACK)));
            assert!(second.is_err());
            failing("wl-copy", false);
            failing("xclip", false);
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), text(USERS));
        }

        #[test]
        fn over_the_xclip_bridge_the_users_text_comes_back_for_x_apps() {
            if !in_child(
                "over_the_xclip_bridge_the_users_text_comes_back_for_x_apps",
                "text/plain;charset=utf-8",
                USERS,
            ) {
                return;
            }
            failing("wl-copy", true);
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let app = dictate(&runtime, WORDS, Duration::from_millis(50));
            assert_eq!(app.join().unwrap(), WORDS.as_bytes());
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), ("UTF8_STRING".into(), USERS.to_vec()));
        }

        #[test]
        fn a_copy_made_while_the_words_wait_is_kept() {
            if !in_child(
                "a_copy_made_while_the_words_wait_is_kept",
                "text/plain",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let app = dictate(&runtime, WORDS, Duration::from_millis(50));
            assert_eq!(app.join().unwrap(), WORDS.as_bytes());
            crate::inject::clipboard::set_clipboard("Copied meanwhile.").unwrap();
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), text(b"Copied meanwhile."));
        }

        #[test]
        fn a_clipboard_that_cannot_be_read_after_the_copy_keeps_a_copy_made_meanwhile() {
            if !in_child(
                "a_clipboard_that_cannot_be_read_after_the_copy_keeps_a_copy_made_meanwhile",
                "text/plain;charset=utf-8",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let mut copier = ClipboardInjector;
            let chord = async {
                failing("wl-paste", true);
                Ok(())
            };
            let injected = runtime
                .block_on(paste(WORDS, &mut copier, chord, Some(GIVE_BACK)))
                .unwrap();
            assert_eq!(injected.method, "paste");
            assert_eq!(clipboard(), text(WORDS.as_bytes()));
            crate::inject::clipboard::set_clipboard("Copied meanwhile.").unwrap();
            std::thread::sleep(SETTLED);
            failing("wl-paste", false);
            assert_eq!(clipboard(), text(b"Copied meanwhile."));
        }

        #[test]
        fn two_dictations_close_together_give_back_the_users_copy() {
            if !in_child(
                "two_dictations_close_together_give_back_the_users_copy",
                "UTF8_STRING",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let first = dictate(&runtime, "First words.", Duration::from_millis(50));
            assert_eq!(first.join().unwrap(), b"First words.");
            let second = dictate(&runtime, WORDS, BUSY);
            assert_eq!(second.join().unwrap(), WORDS.as_bytes());
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), text(USERS));
        }

        #[test]
        fn a_picture_on_the_clipboard_comes_back_as_a_picture() {
            const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\n";
            if !in_child(
                "a_picture_on_the_clipboard_comes_back_as_a_picture",
                "image/png",
                PNG,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let app = dictate(&runtime, WORDS, Duration::from_millis(50));
            assert_eq!(app.join().unwrap(), WORDS.as_bytes());
            std::thread::sleep(SETTLED);
            assert_eq!(clipboard(), ("image/png".into(), PNG.to_vec()));
        }

        #[test]
        fn quitting_gives_the_users_copy_back_at_once() {
            if !in_child(
                "quitting_gives_the_users_copy_back_at_once",
                "text/plain;charset=utf-8",
                USERS,
            ) {
                return;
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let app = dictate(&runtime, WORDS, Duration::from_millis(50));
            assert_eq!(app.join().unwrap(), WORDS.as_bytes());
            crate::inject::give_back::give_back_now();
            assert_eq!(clipboard(), text(USERS));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_paste_still_saves_the_dictation_and_its_recording() {
        const CHILD: &str = "BOLO_TEST_FAILED_PASTE";
        const WORDS: &str = "Keep these words.";
        if std::env::var_os(CHILD).is_some() {
            let (shared, cfg) = clipboard_daemon();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let stt: Arc<dyn crate::stt::SttProvider> =
                Arc::new(crate::stt::tests::ScriptedStt::new(vec![
                    crate::stt::tests::transcript(WORDS),
                ]));
            let mut session = Session::default();
            add_segment(
                &runtime,
                &mut session,
                &stt,
                tone_segment(),
                "rec_5000".into(),
                None,
            );
            let left = finalize(
                &runtime,
                &mut session,
                &mut Injectors::new(&cfg),
                &cfg,
                &shared,
                false,
            );
            assert!(!left, "nothing is left for recovery: the history has it");
            // Alt+I can still type it.
            assert_eq!(shared.lock().unwrap().last_text.as_deref(), Some(WORDS));
            return;
        }
        let home = private_home("failed-paste");
        // The clipboard tools fail, so the paste fails after transcription.
        for tool in ["wl-copy", "xclip"] {
            let path = home.join("bin").join(tool);
            std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
        }
        let logs = run_child(
            "a_failed_paste_still_saves_the_dictation_and_its_recording",
            CHILD,
            &home,
        );
        assert!(
            logs.contains("[daemon] paste failed after saving"),
            "{logs}"
        );
        let rows = history_rows(&home);
        assert_eq!(rows.len(), 1, "{logs}");
        assert_eq!(rows[0]["text"], WORDS);
        assert_eq!(rows[0]["audio_id"], "rec_5000");
        let wav = std::fs::read(home.join(".local/share/bolo/recordings/rec_5000.wav")).unwrap();
        assert_eq!(wav, encode_wav_bytes(&tone_segment().samples_16k).unwrap());
        assert_eq!(recovery_files(&home), Vec::<String>::new());
        assert!(!logs.contains(WORDS));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failed_speech_engine_leaves_the_session_for_recovery() {
        const CHILD: &str = "BOLO_TEST_FAILED_ENGINE";
        const WORDS: &str = "Heard after the engine came back.";
        if std::env::var_os(CHILD).is_some() {
            let (shared, cfg) = clipboard_daemon();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            // The engine fails (a stalled sidecar is timed out and restarted).
            let failing: Arc<dyn crate::stt::SttProvider> =
                Arc::new(crate::stt::tests::ScriptedStt::new(Vec::new()));
            let mut session = Session::default();
            add_segment(
                &runtime,
                &mut session,
                &failing,
                tone_segment(),
                "rec_6000".into(),
                None,
            );
            let left = finalize(
                &runtime,
                &mut session,
                &mut Injectors::new(&cfg),
                &cfg,
                &shared,
                false,
            );
            assert!(left, "the failed session is left for recovery");
            assert_eq!(shared.lock().unwrap().phase, Phase::Idle);
            let drafts = recovery_files(Path::new(&std::env::var_os("HOME").unwrap()));
            assert_eq!(drafts.len(), 1, "{drafts:?}");
            assert!(drafts[0].starts_with("draft_") && drafts[0].ends_with(".json"));

            // The restarted engine answers the recovery pass.
            let working =
                crate::stt::tests::ScriptedStt::new(vec![crate::stt::tests::transcript(WORDS)]);
            let report = runtime.block_on(crate::recovery::recover_pending(&working));
            assert_eq!(report.dictations, 1);
            return;
        }
        let home = private_home("failed-engine");
        let logs = run_child(
            "a_failed_speech_engine_leaves_the_session_for_recovery",
            CHILD,
            &home,
        );
        let rows = history_rows(&home);
        assert_eq!(rows.len(), 1, "{logs}");
        assert_eq!(rows[0]["text"], WORDS);
        assert_eq!(rows[0]["audio_id"], "rec_6000");
        assert!(home
            .join(".local/share/bolo/recordings/rec_6000.wav")
            .exists());
        assert_eq!(recovery_files(&home), Vec::<String>::new());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_recording_that_cannot_be_saved_is_reported_and_kept_for_recovery() {
        const CHILD: &str = "BOLO_TEST_FAILED_WAV";
        const WORDS: &str = "Words whose recording failed.";
        let home_var = std::env::var_os("HOME");
        if std::env::var_os(CHILD).is_some() {
            let (shared, cfg) = clipboard_daemon();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let stt: Arc<dyn crate::stt::SttProvider> =
                Arc::new(crate::stt::tests::ScriptedStt::new(vec![
                    crate::stt::tests::transcript(WORDS),
                    crate::stt::tests::transcript(WORDS),
                ]));
            // Two segments (a pause between them), each checkpointed while
            // it was recorded.
            let mut session = Session::default();
            for id in ["rec_7000", "rec_7001"] {
                let segment = tone_segment();
                let mut checkpoint = crate::recovery::Checkpoint::new(id.into());
                checkpoint.append(&segment.samples_16k);
                let audio_id = checkpoint.hand_over();
                add_segment(&runtime, &mut session, &stt, segment, audio_id, None);
            }
            let left = finalize(
                &runtime,
                &mut session,
                &mut Injectors::new(&cfg),
                &cfg,
                &shared,
                false,
            );
            assert!(left, "the unsaved recordings are left for recovery");
            // The checkpoints outlive the failed WAV writes.
            let home = PathBuf::from(home_var.unwrap());
            for id in ["rec_7000", "rec_7001"] {
                assert!(home
                    .join(format!(".local/share/bolo/recovery/{id}.pcm"))
                    .exists());
            }
            // Once the recordings folder can be written again, recovery
            // restores both recordings; the history already has the words,
            // so nothing is transcribed or added again.
            std::fs::remove_file(home.join(".local/share/bolo/recordings")).unwrap();
            let engine = crate::stt::tests::ScriptedStt::new(vec![crate::stt::tests::transcript(
                "Words heard twice.",
            )]);
            let report = runtime.block_on(crate::recovery::recover_pending(&engine));
            assert!(engine.calls.lock().unwrap().is_empty());
            assert_eq!(report, crate::recovery::Recovered::default());
            return;
        }
        let home = private_home("failed-wav");
        // Paste stubs, so nothing reaches the real clipboard or front app.
        let paste = "#!/bin/sh\n/bin/cat > \"$HOME/paste.txt\"\n";
        for (tool, script) in [
            ("wl-copy", paste),
            ("pbcopy", paste),
            ("osascript", "#!/bin/sh\nexit 0\n"),
        ] {
            let path = home.join("bin").join(tool);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
        }
        // A file where the recordings folder belongs: the WAV write fails.
        std::fs::create_dir_all(home.join(".local/share/bolo")).unwrap();
        std::fs::write(home.join(".local/share/bolo/recordings"), "").unwrap();
        let logs = run_child(
            "a_recording_that_cannot_be_saved_is_reported_and_kept_for_recovery",
            CHILD,
            &home,
        );
        assert!(
            logs.contains("[wav] save failed audio_id=rec_7000"),
            "{logs}"
        );
        let rows = history_rows(&home);
        assert_eq!(rows.len(), 1, "{logs}");
        assert_eq!(rows[0]["id"], "rec_7001");
        assert!(rows[0]["text"].as_str().unwrap().contains(WORDS), "{logs}");
        for id in ["rec_7000", "rec_7001"] {
            let wav =
                std::fs::read(home.join(format!(".local/share/bolo/recordings/{id}.wav"))).unwrap();
            assert_eq!(wav, encode_wav_bytes(&tone_segment().samples_16k).unwrap());
        }
        assert_eq!(recovery_files(&home), Vec::<String>::new());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failure_with_nothing_said_reports_why_then_goes_idle() {
        for kind in ["mic-unavailable", "error"] {
            let (shared, hub, _cfg) = daemon_state();
            let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
            {
                let mut s = shared.lock().unwrap();
                s.session = 2;
                s.gave_pieces = 1;
                s.set_phase(Phase::Recording);
            }
            let events = subscribe(&hub);

            audio_failed(&shared, &pipeline_tx, 2, kind);

            assert_eq!(
                next(&events),
                json!({ "type": "outcome", "kind": kind, "detail": "" })
            );
            assert_eq!(next(&events), json!({ "type": "phase", "phase": "idle" }));
            assert!(pipeline_rx.try_recv().is_err());
        }
    }

    #[test]
    fn a_failed_resume_hands_the_speech_before_the_pause_to_the_pipeline() {
        let (shared, hub, _cfg) = daemon_state();
        let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
        {
            let mut s = shared.lock().unwrap();
            s.session = 4;
            s.set_phase(Phase::Recording);
            s.pause_pending = true;
        }
        assert!(!hand_over(
            &shared,
            &pipeline_tx,
            4,
            Ok(speech(StopReason::Pause)),
            checkpoint(),
            None,
        ));
        assert!(matches!(
            pipeline_rx.try_recv(),
            Ok(PipelineMsg::Segment { session: 4, .. })
        ));
        // Resumed; the microphone does not open again.
        shared.lock().unwrap().set_phase(Phase::Recording);
        let events = subscribe(&hub);

        audio_failed(&shared, &pipeline_tx, 4, "mic-unavailable");

        assert_eq!(
            next(&events),
            json!({ "type": "phase", "phase": "processing" })
        );
        assert!(matches!(
            pipeline_rx.try_recv(),
            Ok(PipelineMsg::Failed {
                session: 4,
                kind: "mic-unavailable"
            })
        ));
    }

    #[test]
    fn finalize_outcome_names_what_happened() {
        let done = |method, interrupted| -> anyhow::Result<Ending> {
            Ok(Ending::Delivered(Transcribed {
                injected: Injected {
                    method,
                    interrupted,
                },
                text: "hello".to_string(),
            }))
        };
        let kind_detail = |e: Event| match e {
            Event::Outcome {
                kind,
                detail,
                chars,
            } => (kind, detail, chars),
            other => panic!("not an outcome: {other:?}"),
        };
        assert_eq!(
            kind_detail(finalize_outcome(&done("macos", None), false)),
            ("done", "pasted", Some(5))
        );
        assert_eq!(
            kind_detail(finalize_outcome(&done("portal", None), false)),
            ("done", "typed", Some(5))
        );
        assert_eq!(
            kind_detail(finalize_outcome(&done("clipboard-fallback", None), false)),
            ("done", "copied", Some(5))
        );
        assert_eq!(
            kind_detail(finalize_outcome(
                &done("macos", Some("focus-changed")),
                false
            )),
            ("paste-interrupted", "focus-changed", Some(5))
        );
        assert_eq!(
            kind_detail(finalize_outcome(&done("macos", None), true)),
            ("max-length", "pasted", Some(5))
        );
        assert_eq!(
            kind_detail(finalize_outcome(&Ok(Ending::Silence), false)),
            ("no-speech", "", None)
        );
        assert_eq!(
            kind_detail(finalize_outcome(&Ok(Ending::NotCaught), false)),
            ("not-caught", "", None)
        );
        assert_eq!(
            kind_detail(finalize_outcome(&Err(anyhow::anyhow!("boom")), false)),
            ("error", "", None)
        );
    }

    #[tokio::test]
    async fn dictation_without_jev_candidates_formats_locally() {
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        cfg.formatting.jev.enabled = true;
        let pieces = vec![
            TranscriptPiece::Spoken("Speech before".to_string()),
            TranscriptPiece::Inserted("const x: number = 42;\nconsole.log(x);".to_string()),
            TranscriptPiece::Spoken("Speech after".to_string()),
        ];
        let (out, breaks) = format_dictation(&pieces, &[2], None, &cfg).await;
        assert_eq!(
            out,
            "Speech before\n\n```typescript\nconst x: number = 42;\nconsole.log(x);\n```\n\nSpeech after"
        );
        assert_eq!(breaks, vec![out.find("Speech after").unwrap()]);
    }

    /// A private copy of the shipped config the socket handler may rewrite.
    fn scratch_config(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bolo-daemon-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::copy("config.toml", &path).unwrap();
        path
    }

    #[test]
    fn pill_style_command_saves_the_config_and_tells_subscribers_live() {
        let (shared, hub, cfg) = daemon_state();
        let events = subscribe(&hub);
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        let path = scratch_config("style");

        let reply = command_with_config(
            "pill-style large",
            &shared,
            &start_tx,
            &pipeline_tx,
            &cfg,
            &path,
        );

        assert_eq!(reply, "ok pill large idle on");
        assert_eq!(
            next(&events),
            json!({ "type": "config", "style": "large", "show_idle": true, "live_words": true })
        );
        assert_eq!(hub.pill().style, PillStyle::Large);
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.pill.style, PillStyle::Large);
        // The comments around the setting survive the rewrite.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("(waveform, timer, Pause, Stop)"), "{text}");

        // The same value again changes nothing and publishes nothing.
        let again = command_with_config(
            "pill-style large",
            &shared,
            &start_tx,
            &pipeline_tx,
            &cfg,
            &path,
        );
        assert_eq!(again, "ok pill large idle on");
        let reply = command_with_config(
            "pill-idle off",
            &shared,
            &start_tx,
            &pipeline_tx,
            &cfg,
            &path,
        );
        assert_eq!(reply, "ok pill large idle off");
        assert_eq!(
            next(&events),
            json!({ "type": "config", "style": "large", "show_idle": false, "live_words": true })
        );
        assert!(!Config::load(&path).unwrap().pill.show_when_idle);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn pill_style_command_rejects_unknown_styles_without_touching_anything() {
        let (shared, hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        let path = scratch_config("bad");
        let before = std::fs::read_to_string(&path).unwrap();

        for line in [
            "pill-style huge",
            "pill-style",
            "pill-idle maybe",
            "pill-idle",
        ] {
            let reply = command_with_config(line, &shared, &start_tx, &pipeline_tx, &cfg, &path);
            assert!(reply.starts_with("err usage:"), "{line}: {reply}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(hub.pill(), cfg.pill);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn subscribe_pill_marks_the_pill_renderer_so_state_banners_can_stand_down() {
        let (shared, hub, cfg) = daemon_state();
        let (start_tx, _start_rx) = crossbeam_channel::unbounded();
        let (pipeline_tx, _pipeline_rx) = crossbeam_channel::unbounded();
        assert!(!hub.pill_visible(), "no pill connected yet");

        // A plain subscriber (`bolo events`) is not a pill.
        let _events = subscribe(&hub);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!hub.pill_visible());

        let (server, mut client) = UnixStream::pair().unwrap();
        writeln!(client, "subscribe pill").unwrap();
        handle_client(
            server,
            &shared,
            &start_tx,
            &pipeline_tx,
            &cfg,
            Path::new("config.toml"),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hub.pill_visible() {
            assert!(Instant::now() < deadline, "pill subscriber never counted");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Hidden style draws nothing, so the banners are the cue again.
        assert!(hub.set_pill(PillConfig {
            style: PillStyle::Hidden,
            ..hub.pill()
        }));
        assert!(!hub.pill_visible());
        // And a pill that went away stops counting.
        assert!(hub.set_pill(PillConfig {
            style: PillStyle::Small,
            ..hub.pill()
        }));
        assert!(hub.pill_visible());
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.pill_visible() {
            assert!(Instant::now() < deadline, "closed pill still counted");
            hub.publish(Event::Phase(Phase::Idle)); // the hub notices on its next write
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_clipboard_helpers_respect_path_shims() {
        const CHILD: &str = "BOLO_TEST_CLIPBOARD_SHIM_CHILD";
        const SHIMMED_READ: &str = "shimmed-pbpaste-value";
        const SHIMMED_WRITE: &str = "shimmed-pbcopy-value";

        if std::env::var_os(CHILD).is_some() {
            let (_, _, cfg) = daemon_state();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let mut injectors = Injectors::new(&cfg);
            runtime
                .block_on(injectors.clipboard_inject(SHIMMED_WRITE))
                .unwrap();
            assert_eq!(read_clipboard().as_deref(), Some(SHIMMED_READ));
            return;
        }

        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let home = std::env::temp_dir().join(format!("bolo-clipboard-shim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir(&home).unwrap();
        for (name, script) in [
            ("pbcopy", "#!/bin/sh\n/bin/cat > \"$HOME/pbcopy.txt\"\n"),
            (
                "pbpaste",
                &format!("#!/bin/sh\nprintf '%s' '{SHIMMED_READ}'\n")[..],
            ),
        ] {
            let command = home.join(name);
            std::fs::write(&command, script).unwrap();
            std::fs::set_permissions(command, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::tests::macos_clipboard_helpers_respect_path_shims",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", &home)
            .env(
                "PATH",
                std::env::join_paths([home.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            std::fs::read_to_string(home.join("pbcopy.txt")).unwrap(),
            SHIMMED_WRITE
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Dictations driven end to end through the real socket commands and the
    /// real pipeline, with a stand-in for the audio thread that ends each
    /// segment the way the endpointer does, on synthetic audio. The speech of
    /// a dictation must reach that dictation's paste and no other.
    mod sessions {
        use super::*;

        const CHILD: &str = "BOLO_TEST_SESSIONS_CHILD";
        /// How long the stand-in endpointer works after a control arrives,
        /// before it hands its segment over (resampling, VAD).
        const ENDPOINTER_WORK: Duration = Duration::from_millis(200);

        /// Runs test `name` again in a child process with a scratch HOME and
        /// shims on PATH, so each pasted dictation lands on its own line of
        /// `$HOME/pastes.log` and nothing reads the real clipboard. Says
        /// whether this is that child, which runs the test body. Nothing it
        /// writes lands outside the scratch HOME: recordings and history go
        /// under HOME.
        fn in_scratch_home(name: &str) -> bool {
            if std::env::var_os(CHILD).is_some() {
                return true;
            }
            use std::os::unix::fs::PermissionsExt;
            use std::process::Command;
            let home =
                std::env::temp_dir().join(format!("bolo-sessions-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir(&home).unwrap();
            let paste =
                "#!/bin/sh\n/bin/cat >> \"$HOME/pastes.log\"\necho >> \"$HOME/pastes.log\"\n";
            let empty = "#!/bin/sh\nexit 1\n";
            for (command, script) in [
                ("pbcopy", paste),
                ("wl-copy", paste),
                ("pbpaste", empty),
                ("wl-paste", empty),
                ("xclip", empty),
                ("osascript", "#!/bin/sh\nif [ \"$1\" = -l ]; then printf 'org.example.App\\tExample App\\n'; fi\n"),
                ("hyprctl", "#!/bin/sh\nprintf '%s\\n' '{\"class\":\"org.example.App\",\"title\":\"Example\"}'\n"),
            ] {
                let path = home.join(command);
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("daemon::tests::sessions::{name}"),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HOME", &home)
                .env(
                    "PATH",
                    std::env::join_paths([
                        home.as_path(),
                        Path::new("/usr/bin"),
                        Path::new("/bin"),
                    ])
                    .unwrap(),
                )
                .output()
                .unwrap();
            let logs = String::from_utf8_lossy(&output.stderr);
            let out = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{out}\n{logs}");
            std::fs::remove_dir_all(home).unwrap();
            false
        }

        /// What the stand-in microphone does when the audio thread starts.
        #[derive(Clone, Copy)]
        enum Mic {
            Opens,
            Fails,
        }

        /// Stands in for the audio thread, through the same hand-over calls:
        /// at each start the microphone opens or fails as `mics` says; an
        /// open one hears speech until a control arrives, then ends the
        /// segment the way the endpointer does.
        fn fake_audio_thread(
            start_rx: Receiver<()>,
            shared: &Arc<Mutex<Shared>>,
            pipeline_tx: &Sender<PipelineMsg>,
            mics: Vec<Mic>,
        ) {
            for ((), mic) in start_rx.iter().zip(mics) {
                let session = shared.lock().unwrap().session;
                if let Mic::Fails = mic {
                    audio_failed(shared, pipeline_tx, session, "mic-unavailable");
                    continue;
                }
                let (control_tx, control_rx) = crossbeam_channel::unbounded();
                mic_opened(&mut shared.lock().unwrap(), control_tx);
                while let Ok(control) = control_rx.recv() {
                    std::thread::sleep(ENDPOINTER_WORK);
                    let reason = match control {
                        Control::ForceStop => StopReason::Force,
                        Control::Pause => StopReason::Pause,
                        Control::CutSegment(text) => StopReason::Splice(text),
                        Control::Fault(why) => StopReason::Fault(why),
                    };
                    if !hand_over(
                        shared,
                        pipeline_tx,
                        session,
                        Ok(speech(reason)),
                        checkpoint(),
                        None,
                    ) {
                        break;
                    }
                }
            }
        }

        struct Lab {
            shared: Arc<Mutex<Shared>>,
            cfg: Config,
            start_tx: Sender<()>,
            pipeline_tx: Sender<PipelineMsg>,
            threads: Vec<std::thread::JoinHandle<()>>,
        }

        impl Lab {
            /// `heard`: what STT makes of each spoken segment, in order.
            fn start(mics: Vec<Mic>, heard: &[&str]) -> Self {
                let (shared, _, mut cfg) = daemon_state();
                cfg.inject.restore_clipboard = false;
                cfg.inject.method = crate::config::InjectMethod::Clipboard;
                cfg.formatting.jev.enabled = false;
                let stt = Arc::new(crate::stt::tests::ScriptedStt::new(
                    heard
                        .iter()
                        .map(|text| crate::stt::tests::transcript(text))
                        .collect(),
                ));
                let (start_tx, start_rx) = crossbeam_channel::unbounded();
                let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
                let audio = {
                    let shared = Arc::clone(&shared);
                    let pipeline_tx = pipeline_tx.clone();
                    std::thread::spawn(move || {
                        fake_audio_thread(start_rx, &shared, &pipeline_tx, mics)
                    })
                };
                let pipeline = {
                    let shared = Arc::clone(&shared);
                    let cfg = cfg.clone();
                    std::thread::spawn(move || {
                        run_pipeline(pipeline_rx, stt, &cfg, &shared).unwrap()
                    })
                };
                Self {
                    shared,
                    cfg,
                    start_tx,
                    pipeline_tx,
                    threads: vec![audio, pipeline],
                }
            }

            fn command(&self, line: &str) -> String {
                command(
                    line,
                    &self.shared,
                    &self.start_tx,
                    &self.pipeline_tx,
                    &self.cfg,
                )
            }

            fn wait_for(&self, what: &str, done: impl Fn(&Shared) -> bool) {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !done(&self.shared.lock().unwrap()) {
                    assert!(Instant::now() < deadline, "timed out waiting for {what}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }

            fn listening(&self) {
                self.wait_for("the microphone", |s| s.control_tx.is_some());
            }

            /// The dictation is over and the audio thread let go of the mic.
            fn idle(&self) {
                self.wait_for("the dictation to end", |s| {
                    s.phase == Phase::Idle && s.control_tx.is_none()
                });
            }

            /// One whole dictation: start, speak, stop.
            fn dictate(&self) {
                assert_eq!(self.command("toggle"), "ok recording");
                self.listening();
                // Past the double-tap guard of the start.
                self.shared.lock().unwrap().toggle_t0 = None;
                assert_eq!(self.command("toggle"), "ok stopping");
                self.idle();
            }

            /// Everything pasted, one dictation per entry.
            fn pastes(self) -> Vec<String> {
                drop(self.start_tx);
                drop(self.pipeline_tx);
                for thread in self.threads {
                    thread.join().unwrap();
                }
                let home = std::env::var_os("HOME").unwrap();
                std::fs::read_to_string(Path::new(&home).join("pastes.log"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect()
            }
        }

        #[test]
        fn finishing_right_after_a_pause_keeps_its_speech_in_that_dictation() {
            if !in_scratch_home("finishing_right_after_a_pause_keeps_its_speech_in_that_dictation")
            {
                return;
            }
            let lab = Lab::start(
                vec![Mic::Opens, Mic::Opens],
                &["First dictation.", "Second dictation."],
            );
            assert_eq!(lab.command("toggle"), "ok recording");
            lab.listening();
            assert_eq!(lab.command("pause"), "ok paused");
            // Finish at once: the endpointer may still be handing over the
            // speech before the pause.
            assert_eq!(lab.command("toggle"), "ok finishing");
            lab.idle();
            lab.dictate();
            assert_eq!(lab.pastes(), ["First dictation.", "Second dictation."]);
        }

        #[test]
        fn a_note_about_a_sound_goes_to_the_history_but_is_not_pasted() {
            if !in_scratch_home("a_note_about_a_sound_goes_to_the_history_but_is_not_pasted") {
                return;
            }
            let heard = ["[Music]", "[Silence] Send it.", "(knocking)"];
            let lab = Lab::start(vec![Mic::Opens, Mic::Opens, Mic::Opens], &heard);
            for _ in heard {
                lab.dictate();
            }
            assert_eq!(lab.pastes(), ["[Silence] Send it."]);
            let home = std::env::var_os("HOME").unwrap();
            let history = Path::new(&home).join(".local/share/bolo/history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(history)
                .unwrap()
                .lines()
                .map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap())
                .map(|row| row["text"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(kept, heard);
        }

        #[test]
        fn a_resume_without_a_microphone_delivers_the_speech_before_the_pause() {
            if !in_scratch_home(
                "a_resume_without_a_microphone_delivers_the_speech_before_the_pause",
            ) {
                return;
            }
            let lab = Lab::start(
                vec![Mic::Opens, Mic::Fails, Mic::Opens],
                &["First dictation.", "Second dictation."],
            );
            assert_eq!(lab.command("toggle"), "ok recording");
            lab.listening();
            assert_eq!(lab.command("pause"), "ok paused");
            // Resume: the microphone is gone now.
            assert_eq!(lab.command("pause"), "ok recording");
            lab.idle();
            lab.dictate();
            assert_eq!(lab.pastes(), ["First dictation.", "Second dictation."]);
        }

        #[test]
        fn a_late_message_of_a_finished_dictation_joins_no_other() {
            if !in_scratch_home("a_late_message_of_a_finished_dictation_joins_no_other") {
                return;
            }
            let lab = Lab::start(
                vec![Mic::Opens, Mic::Opens],
                &["First dictation.", "Second dictation."],
            );
            lab.dictate();
            let first = lab.shared.lock().unwrap().session;
            for msg in [
                PipelineMsg::Insert {
                    session: first,
                    text: "Late clipboard text.".to_string(),
                },
                PipelineMsg::Finalize { session: first },
            ] {
                lab.pipeline_tx.send(msg).unwrap();
            }
            lab.dictate();
            assert_eq!(lab.pastes(), ["First dictation.", "Second dictation."]);
        }

        #[test]
        fn pause_and_resume_emit_paused_then_recording() {
            // Pausing snapshots the clipboard, so this runs where the
            // clipboard is a shim, never the real one.
            if !in_scratch_home("pause_and_resume_emit_paused_then_recording") {
                return;
            }
            let (shared, hub, cfg) = daemon_state();
            let (start_tx, _start_rx) = crossbeam_channel::unbounded();
            let (pipeline_tx, pipeline_rx) = crossbeam_channel::unbounded();
            let (control_tx, control_rx) = crossbeam_channel::unbounded();
            {
                let mut s = shared.lock().unwrap();
                s.session = 7;
                s.set_phase(Phase::Recording);
                mic_opened(&mut s, control_tx);
            }
            let events = subscribe(&hub);
            // The endpointer ends its segment on the pause.
            let endpointer = {
                let shared = Arc::clone(&shared);
                let pipeline_tx = pipeline_tx.clone();
                std::thread::spawn(move || {
                    assert!(matches!(control_rx.recv(), Ok(Control::Pause)));
                    hand_over(
                        &shared,
                        &pipeline_tx,
                        7,
                        Ok(speech(StopReason::Pause)),
                        checkpoint(),
                        None,
                    )
                })
            };

            assert_eq!(
                command("pause", &shared, &start_tx, &pipeline_tx, &cfg),
                "ok paused"
            );
            assert!(!endpointer.join().unwrap());
            // Paused only once the speech before the pause is queued.
            assert!(matches!(
                pipeline_rx.try_recv(),
                Ok(PipelineMsg::Segment { session: 7, .. })
            ));
            assert_eq!(next(&events), json!({ "type": "phase", "phase": "paused" }));
            assert_eq!(
                command("pause", &shared, &start_tx, &pipeline_tx, &cfg),
                "ok recording"
            );
            assert_eq!(
                next(&events),
                json!({ "type": "phase", "phase": "recording" })
            );
        }
    }
}
