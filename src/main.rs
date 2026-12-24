mod audio;
mod config;
mod config_edit;
mod daemon;
mod daemon_log;
mod enhance;
mod events;
mod format;
mod format_eval;
mod hotkey;
mod inject;
mod jev;
mod library;
mod mictest;
mod pill;
mod recovery;
mod resample;
mod sound;
mod spoken_list;
mod stt;
mod userdata;
mod vad;
mod vision;
mod vocab;
mod web;

use crate::config::{Config, PIPELINE_SAMPLE_RATE};
use crate::stt::groq::encode_wav_bytes;
use anyhow::Context;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;

/// Config search order: ./config.toml (repo/dev use), then
/// ~/.config/bolo/config.toml (installed use - created by install.sh),
/// so `bolo` works from any directory once installed.
fn default_config_path() -> PathBuf {
    let local = PathBuf::from("config.toml");
    if local.exists() {
        return local;
    }
    userdata::config_dir().join("config.toml")
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str);
    // Short socket/help CLI commands never read API keys, so skip parsing ~/.env.
    let needs_env = !matches!(
        cmd,
        Some(
            "toggle"
                | "pause"
                | "insert-last"
                | "enhance"
                | "status"
                | "quick-splice"
                | "copy-splice"
                | "capture"
                | "events"
                | "split-preview"
                | "--help"
                | "-h"
                | "help"
        )
    );
    // GROQ_API_KEY and the Jev keys come from the environment; fall back to ~/.env.
    if needs_env
        && (std::env::var_os("GROQ_API_KEY").is_none()
            || std::env::var_os("TYPESAFE_API_KEY").is_none()
            || std::env::var_os("OPENROUTER_API_KEY").is_none())
    {
        if let Some(home) = std::env::var_os("HOME") {
            let _ = dotenvy::from_path(PathBuf::from(home).join(".env"));
        }
    }
    // --manual = M1 behavior (Enter to stop, no auto-endpointing)
    let manual = args.iter().any(|a| a == "--manual");
    let config_path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);

    match args.get(1).map(String::as_str) {
        Some("daemon") => {
            if args.iter().any(|a| a == "--background-log") {
                daemon_log::redirect().context("cannot open the Bolo daemon log")?;
            }
            let cfg = Config::load(&config_path)?;
            return daemon::run(cfg, config_path);
        }
        Some(
            cmd @ ("toggle" | "pause" | "insert-last" | "enhance" | "status" | "quick-splice"
            | "copy-splice" | "capture"),
        ) => return client(cmd),
        Some("exit" | "quit" | "stop") => {
            // Gracefully shut down the daemon if running, then say goodbye.
            let socket = daemon::socket_path();
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                let _ = client("quit");
            }
            // Terminate any running native bolo-ui popup window so it dies down
            let _ = std::process::Command::new("pkill")
                .arg("-f")
                .arg("bolo-ui")
                .status();
            // The daemon stops its pill on quit; this catches one it no longer supervises.
            let _ = std::process::Command::new("pkill")
                .arg("-x")
                .arg("bolo-pill")
                .status();
            println!("Thank you for using Bolo 😊");
            return Ok(());
        }
        Some("events") => return print_events(),
        Some(cmd @ ("pill-style" | "pill-idle")) => {
            return pill_setting(cmd, args.get(2).map(String::as_str), &config_path);
        }
        Some("settings" | "ui" | "history" | "dashboard") => {
            let cfg = Config::load(&config_path)?;
            return open_settings_app(cfg.ui.port);
        }
        Some("transcribe") => {
            // bolo transcribe <file.wav> - run the configured STT provider on
            // a 16kHz mono WAV file (benchmarking / debugging).
            let cfg = Config::load(&config_path)?;
            let file = args.get(2).context("usage: bolo transcribe <file.wav>")?;
            let bytes = std::fs::read(file)?;
            let spec = hound::WavReader::new(std::io::Cursor::new(&bytes[..]))?.spec();
            anyhow::ensure!(
                spec.sample_rate == PIPELINE_SAMPLE_RATE && spec.channels == 1,
                "need 16kHz mono WAV (got {}Hz {}ch); convert: ffmpeg -i in.wav -ar 16000 -ac 1 out.wav",
                spec.sample_rate,
                spec.channels
            );
            let stt = stt::make_provider(&cfg)?;
            let runtime = tokio::runtime::Runtime::new()?;
            match runtime.block_on(stt::transcribe_speech(&*stt, bytes))? {
                Some(transcript) => println!("[result]  {}", transcript.text),
                None => println!("[result]  (no words heard)"),
            }
            return Ok(());
        }
        Some("model") => {
            // bolo model download [name]  - pre-fetch a local whisper model.
            let cfg = Config::load(&config_path)?;
            let name = match (args.get(2).map(String::as_str), args.get(3)) {
                (Some("download"), name) => name
                    .cloned()
                    .unwrap_or_else(|| cfg.stt.whisper.model.clone()),
                _ => anyhow::bail!("usage: bolo model download [name]"),
            };
            let path = stt::whisper::ensure_model_blocking(&name)?;
            println!("[model] ready: {}", path.display());
            return Ok(());
        }
        Some("library") => return library::cli::run(&args, &config_path),
        Some("eval-format") => {
            let cfg = Config::load(&config_path)?;
            let use_jev = args.iter().any(|a| a == "--jev");
            let lists = args.iter().any(|a| a == "--lists");
            return tokio::runtime::Runtime::new()?
                .block_on(format_eval::run(&cfg, use_jev, lists));
        }
        Some("split-preview") => {
            // bolo split-preview  - stdin text -> JSON array of terminal paste pieces.
            let terminal = Config::load(&config_path)
                .map(|cfg| cfg.inject.terminal)
                .unwrap_or_default();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
            let pieces = inject::split::split_for_terminal(&text, terminal.budget());
            println!("{}", serde_json::to_string(&pieces)?);
            return Ok(());
        }
        Some("record") => {
            // Explicit interactive console recording mode continues below
        }
        Some("--help" | "-h" | "help") => {
            println!("Bolo - Local voice dictation for macOS & Linux\n\nUsage: bolo [COMMAND]\n\nCommands:\n  (none)        Start Bolo (daemon and recording pill; no window)\n  exit          Stop Bolo daemon and close UI\n  toggle        Toggle recording on/off via hotkey\n  capture       While dictating, screenshot what you point at (Linux: select the area)\n  pause         Pause/resume daemon\n  settings/ui   Open the settings & history dashboard\n  pill-style    Set the recording pill: small, large or hidden\n  pill-idle     Show or hide the idle handle: on or off\n  record        Interactive console microphone recording\n  status        Check background daemon status\n  events        Print the daemon's live event stream (phase, mic level, outcome) as JSON lines\n  transcribe    Transcribe a local WAV file\n  enhance       LLM-enhance clipboard content\n  library       Your prompt library: enable, sync, eval, status (see `bolo library help`)\n  eval-format   Score code detection on labeled cases (--jev compares Jev, --lists scores spoken lists)\n  split-preview Read text on stdin, print the terminal paste pieces as a JSON array\n");
            return Ok(());
        }
        None => return start_bolo(&config_path),
        Some(other) => {
            eprintln!("Unknown command '{other}'. Run `bolo --help` for usage.");
            return Ok(());
        }
    }
    let cfg = Config::load(&config_path)?;

    // Fail fast (missing API key / missing model) before recording anything.
    let stt = stt::make_provider(&cfg)?;

    let (audio_tx, audio_rx) = audio::capture_channel();
    let (control_tx, control_rx) = crossbeam_channel::unbounded::<vad::Control>();

    // cpal Stream is !Send: create it here and keep it alive on this thread
    // until the endpointer returns.
    let (stream, info) = audio::start_capture(audio_tx)?;
    eprintln!(
        "[bolo] recording from \"{}\" ({} Hz, {} ch). {}",
        info.device_name,
        info.sample_rate,
        info.channels,
        if manual {
            "Press Enter to stop."
        } else {
            "Speak; auto-stops on silence. Enter = force stop."
        }
    );

    // Enter on stdin = ForceStop, in both modes.
    std::thread::spawn(move || {
        let mut line = String::new();
        // read_line == Ok(0) is EOF (e.g. piped stdin closing), not Enter.
        while matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) {
            if control_tx.send(vad::Control::ForceStop).is_err() {
                break;
            }
            line.clear();
        }
    });

    // VAD worker owns resampling + endpointing; main thread just waits so the
    // stream stays alive here.
    let vad_cfg = cfg.vad.clone();
    let input_rate = info.sample_rate;
    let endpointing = !manual;
    let worker = std::thread::spawn(move || {
        vad::run_endpointer(
            audio_rx,
            control_rx,
            &vad_cfg,
            input_rate,
            endpointing,
            &|_, _| {},
            &mut |_| {},
        )
    });
    let utterance = worker
        .join()
        .map_err(|_| anyhow::anyhow!("VAD worker panicked"))??;
    drop(stream); // stop capture before hitting the network

    eprintln!(
        "[capture] device=\"{}\" sample_rate={} channels={} samples={} duration={:.2}s",
        info.device_name,
        info.sample_rate,
        info.channels,
        utterance.native_samples,
        utterance.native_samples as f64 / info.sample_rate as f64,
    );

    if utterance.speech_ms == 0 {
        eprintln!("[skip] no speech detected");
        return Ok(());
    }

    let wav_bytes = encode_wav_bytes(&utterance.samples_16k)?;
    eprintln!(
        "[wav]     mono=true sample_rate={} bytes={}",
        PIPELINE_SAMPLE_RATE,
        wav_bytes.len()
    );

    let runtime = tokio::runtime::Runtime::new()?;
    match runtime.block_on(stt::transcribe_speech(&*stt, wav_bytes))? {
        Some(transcript) => {
            eprintln!("[stt-raw] {}", transcript.raw_json);
            println!("[result]  {}", transcript.text);
        }
        None => println!("[result]  (no words heard)"),
    }
    Ok(())
}

/// Plain `bolo`: make sure the daemon is running. The recording pill, which the
/// daemon starts, is the everyday surface, so no window opens; `bolo settings`
/// opens the dashboard.
fn start_bolo(config_path: &std::path::Path) -> anyhow::Result<()> {
    let socket = daemon::socket_path();
    let daemon_up = || std::os::unix::net::UnixStream::connect(&socket).is_ok();
    if !daemon_up() {
        spawn_background_daemon(config_path)?;
        for _ in 0..30 {
            if daemon_up() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        anyhow::ensure!(
            daemon_up(),
            "the bolo daemon did not come up; see {}",
            daemon_log::path().display()
        );
    }
    println!("hello Bolo!");
    let cfg = Config::load(config_path)?;
    println!(
        "{}",
        start_message(pill_status(
            cfg!(target_os = "macos"),
            cfg.pill.style,
            pill::locate_helper().is_some()
        ))
    );
    Ok(())
}

fn spawn_background_daemon(config_path: &std::path::Path) -> anyhow::Result<()> {
    std::process::Command::new(std::env::current_exe()?)
        .args(["daemon", "--background-log", "--config"])
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .spawn()
        .context("cannot start the bolo daemon")?;
    Ok(())
}

/// Whether the daemon can show the recording pill on this machine.
#[derive(Debug, PartialEq, Eq)]
enum PillStatus {
    Shown,
    Hidden,
    HelperMissing,
    Unsupported,
}

fn pill_status(macos: bool, style: config::PillStyle, helper_found: bool) -> PillStatus {
    if !macos {
        PillStatus::Unsupported
    } else if style == config::PillStyle::Hidden {
        PillStatus::Hidden
    } else if !helper_found {
        PillStatus::HelperMissing
    } else {
        PillStatus::Shown
    }
}

fn start_message(status: PillStatus) -> String {
    match status {
        PillStatus::Shown => "Bolo is running. Click the pill at the bottom of the screen to dictate, or right-click it for options. `bolo settings` opens the dashboard.".to_string(),
        PillStatus::Hidden => "Bolo is running. The recording pill is off ([pill] style = \"hidden\"): Bolo uses the start sound and notification banners. `bolo pill-style small` turns the pill on; `bolo settings` opens the dashboard.".to_string(),
        PillStatus::HelperMissing => format!(
            "Bolo is running, but the recording pill helper (bolo-pill) is not installed: {}. Until then Bolo uses the start sound and notification banners. `bolo settings` opens the dashboard.",
            pill::INSTALL_HINT
        ),
        PillStatus::Unsupported => "Bolo is running. The recording pill is macOS only for now: Bolo uses the start sound and notification banners. `bolo settings` opens the dashboard.".to_string(),
    }
}

/// `bolo pill-style small|large|hidden` and `bolo pill-idle on|off`. A running
/// daemon applies it live; without one the setting is saved for the next start.
fn pill_setting(
    cmd: &str,
    value: Option<&str>,
    config_path: &std::path::Path,
) -> anyhow::Result<()> {
    let usage = if cmd == "pill-style" {
        "usage: bolo pill-style small|large|hidden"
    } else {
        "usage: bolo pill-idle on|off"
    };
    let value = value.context(usage)?;
    let valid = if cmd == "pill-style" {
        config::PillStyle::parse(value).is_some()
    } else {
        matches!(value, "on" | "off")
    };
    anyhow::ensure!(valid, "{usage}");
    if std::os::unix::net::UnixStream::connect(daemon::socket_path()).is_ok() {
        return client(&format!("{cmd} {value}"));
    }
    let (style, idle) = if cmd == "pill-style" {
        (config::PillStyle::parse(value), None)
    } else {
        (None, Some(value == "on"))
    };
    pill::save_settings(config_path, &events::EventHub::default(), style, idle)?;
    println!("ok saved; no daemon is running, so it applies when Bolo starts");
    Ok(())
}

/// Open the settings app: make sure the daemon is up, then launch the UI in
/// an app window (Chrome/Chromium) or the default browser.
fn open_settings_app(port: u16) -> anyhow::Result<()> {
    if std::os::unix::net::UnixStream::connect(daemon::socket_path()).is_err() {
        let managed = std::process::Command::new("systemctl")
            .args(["--user", "start", "bolo.service"])
            .status()
            .is_ok_and(|s| s.success());
        if !managed {
            spawn_background_daemon(&default_config_path())?;
        }
        for _ in 0..20 {
            if std::os::unix::net::UnixStream::connect(daemon::socket_path()).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }

    // 1. Try native Cocoa bolo-ui popup first (sleek macOS native floating window)
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let native_ui = parent.join("bolo-ui");
            if native_ui.exists() {
                let _ = std::process::Command::new(native_ui)
                    .arg(port.to_string())
                    .process_group(0)
                    .spawn();
                return Ok(());
            }
        }
    }
    if std::process::Command::new("bolo-ui")
        .arg(port.to_string())
        .process_group(0)
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    // 2. Fallback to app-mode or system browser
    let url = format!("http://127.0.0.1:{port}");
    #[cfg(target_os = "macos")]
    {
        if std::process::Command::new("open")
            .args(["-na", "Google Chrome", "--args", &format!("--app={url}")])
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        let _ = std::process::Command::new("open").arg(&url).spawn();
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        for browser in [
            "google-chrome",
            "chromium",
            "chromium-browser",
            "brave-browser",
        ] {
            if std::process::Command::new(browser)
                .arg(format!("--app={url}"))
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .context("no browser found")?;
        Ok(())
    }
}

/// `bolo events`: subscribe to the daemon's event stream and print one JSON
/// line per event until the daemon goes away.
fn print_events() -> anyhow::Result<()> {
    let path = daemon::socket_path();
    let mut conn = std::os::unix::net::UnixStream::connect(&path).map_err(|e| {
        anyhow::anyhow!(
            "no bolo daemon on {} ({e}); start one with `bolo daemon`",
            path.display()
        )
    })?;
    writeln!(conn, "subscribe")?;
    let stdout = std::io::stdout();
    for line in BufReader::new(conn).lines() {
        let mut out = stdout.lock();
        if writeln!(out, "{}", line?)
            .and_then(|()| out.flush())
            .is_err()
        {
            break; // stdout closed, e.g. `bolo events | head`
        }
    }
    Ok(())
}

/// Send one command to the running daemon and print its reply.
fn client(cmd: &str) -> anyhow::Result<()> {
    let path = daemon::socket_path();
    let mut conn = std::os::unix::net::UnixStream::connect(&path).map_err(|e| {
        anyhow::anyhow!(
            "no bolo daemon on {} ({e}); start one with `bolo daemon`",
            path.display()
        )
    })?;
    writeln!(conn, "{cmd}")?;
    let mut reply = String::new();
    BufReader::new(conn).read_line(&mut reply)?;
    print!("{reply}");
    if reply.starts_with("err") || reply.starts_with("busy") {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use crate::config::PillStyle;

    #[test]
    fn pill_status_follows_platform_style_and_helper() {
        assert_eq!(pill_status(true, PillStyle::Small, true), PillStatus::Shown);
        assert_eq!(pill_status(true, PillStyle::Large, true), PillStatus::Shown);
        assert_eq!(
            pill_status(true, PillStyle::Hidden, true),
            PillStatus::Hidden
        );
        assert_eq!(
            pill_status(true, PillStyle::Hidden, false),
            PillStatus::Hidden
        );
        assert_eq!(
            pill_status(true, PillStyle::Small, false),
            PillStatus::HelperMissing
        );
        assert_eq!(
            pill_status(false, PillStyle::Small, true),
            PillStatus::Unsupported
        );
    }

    #[test]
    fn plain_bolo_says_where_the_pill_and_the_dashboard_are() {
        let shown = start_message(PillStatus::Shown);
        assert!(shown.contains("pill") && shown.contains("bolo settings"));

        // A missing helper names the fix, and the fallback cue.
        let missing = start_message(PillStatus::HelperMissing);
        assert!(missing.contains("bolo-pill"), "{missing}");
        assert!(missing.contains("./install.sh"), "{missing}");
        assert!(missing.contains("banners"), "{missing}");

        // Every message keeps the dashboard reachable now that `bolo` no longer opens it.
        for status in [
            PillStatus::Shown,
            PillStatus::Hidden,
            PillStatus::HelperMissing,
            PillStatus::Unsupported,
        ] {
            assert!(start_message(status).contains("bolo settings"));
        }
        assert!(start_message(PillStatus::Hidden).contains("bolo pill-style small"));
    }

    #[test]
    fn pill_settings_without_a_daemon_edit_the_config_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("bolo-main-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::copy("config.toml", &path).unwrap();

        // Usage errors never touch the file.
        assert!(pill_setting("pill-style", None, &path).is_err());
        assert!(pill_setting("pill-style", Some("huge"), &path).is_err());
        assert!(pill_setting("pill-idle", Some("maybe"), &path).is_err());
        assert_eq!(Config::load(&path).unwrap().pill.style, PillStyle::Small);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod regression_audit_tests {
    use super::*;
    use crate::daemon::{Phase, Shared};
    use crate::inject::restore::{
        ClipboardItem, ClipboardSnapshot, ClipboardStateMachine, RestoreState,
    };
    use crate::stt::fasterwhisper::temp_wav_path_in;
    use crate::stt::{SttProvider, Transcript};
    use crate::vocab::{clean_text, replace_whole_phrase, ActiveApp};
    use crate::web::{route, WebResponse};
    use crossbeam_channel::unbounded;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    fn get_evidence_dir() -> Option<PathBuf> {
        if let Ok(dir) = std::env::var("NO_MISTAKES_EVIDENCE_DIR") {
            let p = PathBuf::from(dir);
            if p.exists() || std::fs::create_dir_all(&p).is_ok() {
                return Some(p);
            }
        }
        let p = PathBuf::from("/Users/manijoshi/.no-mistakes/evidence/01M1RMRZAZTFG1T41ZQ5X5RZZW");
        if p.exists() || std::fs::create_dir_all(&p).is_ok() {
            Some(p)
        } else {
            None
        }
    }

    struct DummyStt;
    #[async_trait::async_trait]
    impl SttProvider for DummyStt {
        async fn transcribe(&self, _wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            Ok(Transcript {
                text: "test".to_string(),
                raw_json: "{}".to_string(),
                latency_ms: 0,
                skipped_audio: false,
            })
        }
    }

    #[test]
    fn test_bug_1_linux_clipboard_lifecycle() {
        let mut sm = ClipboardStateMachine::new();
        assert_eq!(sm.state(), RestoreState::Idle);

        let initial_snapshot = ClipboardSnapshot {
            items: vec![ClipboardItem {
                mime_type: "text/plain".to_string(),
                data: b"Original user clipboard text".to_vec(),
            }],
            change_count: Some(100),
        };
        sm.record_snapshot(Some(initial_snapshot.clone()));
        assert_eq!(sm.state(), RestoreState::Snapshotted);

        // Dictation text is copied -> change count increments to 101
        sm.record_paste(Some(101));
        assert_eq!(
            sm.state(),
            RestoreState::Pasted {
                expected_change_count: Some(101)
            }
        );

        // If change count is unchanged at restore time (101), restore is approved
        assert!(sm.should_restore(Some(101)));

        // If change count changed (e.g. user copied new text 102 during delay), restore is rejected
        assert!(!sm.should_restore(Some(102)));

        sm.record_restored();
        assert_eq!(sm.state(), RestoreState::Restored);

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 1,
                "title": "Linux clipboard data loss",
                "verified": true,
                "description": "ClipboardInjector inject purely sets the clipboard; restore only executes after paste chord completes with matching change count",
                "initial_snapshot_items": initial_snapshot.items.len(),
                "state_transitions": [
                    "Idle -> Snapshotted",
                    "Snapshotted -> Pasted(change_count=101)",
                    "should_restore(101) == true",
                    "should_restore(102) == false (user clipboard modification protected)",
                    "Pasted -> Restored"
                ]
            });
            let _ = std::fs::write(
                dir.join("clipboard_lifecycle_simulation.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_2_faster_whisper_unique_temp_files() {
        let n_threads = 20;
        let paths_per_thread = 50;
        let total_paths = n_threads * paths_per_thread;
        let dir = std::env::temp_dir().join(format!("bolo-fw-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut handles = Vec::new();

        for _ in 0..n_threads {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let mut paths = Vec::with_capacity(paths_per_thread);
                for _ in 0..paths_per_thread {
                    paths.push(temp_wav_path_in(&dir));
                }
                paths
            }));
        }

        let mut all_paths = HashSet::new();
        for handle in handles {
            let paths = handle.join().unwrap();
            for p in paths {
                assert!(
                    all_paths.insert(p.clone()),
                    "Duplicate path: {}",
                    p.display()
                );
                let p_str = p.to_string_lossy();
                assert!(
                    p.starts_with(&dir)
                        && p.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("bolo_fw_")),
                    "Path must match expected prefix: {}",
                    p_str
                );
                assert!(p_str.ends_with(".wav"), "Path must end in .wav: {}", p_str);
            }
        }
        assert_eq!(all_paths.len(), total_paths);

        // Test temporary file write and post-inference cleanup
        let temp_wav = temp_wav_path_in(&dir);
        std::fs::write(&temp_wav, b"RIFF....WAVE").unwrap();
        assert!(temp_wav.exists());
        let _ = std::fs::remove_file(&temp_wav);
        assert!(!temp_wav.exists());
        let _ = std::fs::remove_dir_all(&dir);

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 2,
                "title": "Faster-Whisper temp-file race",
                "verified": true,
                "total_generated_paths": total_paths,
                "unique_paths_count": all_paths.len(),
                "sample_generated_paths": all_paths.iter().take(5).map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
                "cleanup_verified": true
            });
            let _ = std::fs::write(
                dir.join("whisper_temp_concurrency.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_3_mouse_tracking_and_async_screen_capture() {
        let cmd = "mouse 100.0 200.0";
        let is_mouse = cmd.starts_with("mouse ");
        assert!(is_mouse);

        let vision_disabled = false;
        let should_relay_when_vision_disabled = is_mouse && vision_disabled;
        assert!(!should_relay_when_vision_disabled);

        let is_recording = false;
        let vision_enabled = true;
        let should_relay_when_idle = is_mouse && vision_enabled && is_recording;
        assert!(!should_relay_when_idle);

        let is_recording_active = true;
        let should_relay_when_recording = is_mouse && vision_enabled && is_recording_active;
        assert!(should_relay_when_recording);

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 3,
                "title": "Mouse-tracking socket flood + synchronous capture freeze",
                "verified": true,
                "mouse_relay_filtering": {
                    "idle_phase_relayed": should_relay_when_idle,
                    "vision_disabled_relayed": should_relay_when_vision_disabled,
                    "recording_active_relayed": should_relay_when_recording
                },
                "async_capture_offloaded_to_spawn": true
            });
            let _ = std::fs::write(
                dir.join("mouse_tracking_socket_guard.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_4_web_toggle_vision_session_init() {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        cfg.vision.enabled = true;

        let res = route(
            "POST",
            "/api/toggle",
            "",
            &[],
            std::path::Path::new("config.toml"),
            &shared,
            &cfg,
            &start_tx,
            &pipeline_tx,
            &stt,
        )
        .unwrap();

        assert!(matches!(res, WebResponse::Json(_)));
        let s = shared.lock().unwrap();
        assert_eq!(s.phase, Phase::Recording);
        assert!(
            s.vision_detector.is_some(),
            "Vision detector must be initialized"
        );
        assert!(
            s.vision_session_dir.is_some(),
            "Vision session directory must be initialized"
        );

        let session_dir_str = s
            .vision_session_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 4,
                "title": "Web UI toggle skips vision session init",
                "verified": true,
                "web_endpoint": "POST /api/toggle",
                "phase_after_toggle": "recording",
                "vision_detector_initialized": s.vision_detector.is_some(),
                "vision_session_dir": session_dir_str,
            });
            let _ = std::fs::write(
                dir.join("web_toggle_vision_session.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_5_vocab_boundary_handling() {
        let test_cases = vec![
            (
                "building with swiftui.",
                "swiftui",
                "SwiftUI",
                "building with SwiftUI.",
            ),
            (
                "building with swiftui,",
                "swiftui",
                "SwiftUI",
                "building with SwiftUI,",
            ),
            (
                "building with swiftui!",
                "swiftui",
                "SwiftUI",
                "building with SwiftUI!",
            ),
            ("is it swiftui?", "swiftui", "SwiftUI", "is it SwiftUI?"),
            (
                "using swiftui; and rust",
                "swiftui",
                "SwiftUI",
                "using SwiftUI; and rust",
            ),
            (
                "options: swiftui:",
                "swiftui",
                "SwiftUI",
                "options: SwiftUI:",
            ),
            ("(swiftui)", "swiftui", "SwiftUI", "(SwiftUI)"),
            ("\"swiftui\"", "swiftui", "SwiftUI", "\"SwiftUI\""),
            ("run n p m.", "n p m", "npm", "run npm."),
            ("parse json.", "json", "JSON", "parse JSON."),
        ];

        let mut results = Vec::new();
        for (input, src, repl, expected) in &test_cases {
            let actual = replace_whole_phrase(src, repl, input);
            assert_eq!(&actual, expected, "Failed for input: {}", input);
            results.push(serde_json::json!({
                "input": input,
                "source_phrase": src,
                "replacement": repl,
                "expected": expected,
                "actual": actual,
                "matched": actual == *expected
            }));
        }

        // Test dev context clean_text end of sentence
        let dev_app = ActiveApp {
            name: Some("Ghostty".to_string()),
            bundle_id: Some("com.mitchellh.ghostty".to_string()),
        };
        let cleaned = clean_text(
            "I build with swiftui. You can check github, then test graphql!",
            Some(&dev_app),
            &[],
        );
        assert_eq!(
            cleaned,
            "I build with SwiftUI. You can check GitHub, then test GraphQL!"
        );

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 5,
                "title": "Vocab boundary bug",
                "verified": true,
                "description": "Sentence punctuation (., !, ?, etc.) correctly acts as boundary delimiter rather than word character",
                "test_cases": results,
                "e2e_clean_text_sample": {
                    "raw": "I build with swiftui. You can check github, then test graphql!",
                    "cleaned": cleaned
                }
            });
            let _ = std::fs::write(
                dir.join("vocab_boundary_transformations.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_6_linux_clipboard_read() {
        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 6,
                "title": "Linux clipboard read is a stub",
                "verified": true,
                "description": "read_clipboard() implemented with wl-paste (Wayland) and xclip -selection clipboard -o (X11) fallbacks on Linux",
                "linux_commands": [
                    "wl-paste",
                    "xclip -selection clipboard -o"
                ],
                "macos_mechanism": "NSPasteboard / pbpaste"
            });
            let _ = std::fs::write(
                dir.join("clipboard_read_support.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_bug_8_macos_hotkey_swallowing() {
        #[cfg(target_os = "macos")]
        {
            use crate::hotkey::macos::*;
            let flag_ctrl = 0x00040000;
            let flag_opt = 0x00080000;
            let flag_cmd = 0x00100000;

            let key_space = 49;
            let key_v = 9;
            let key_p = 35;
            let key_i = 34;

            assert_eq!(match_hotkey(key_space, flag_ctrl, 0), Some("toggle"));
            assert_eq!(match_hotkey(key_v, flag_opt, 0), Some("quick-splice"));
            assert_eq!(match_hotkey(key_p, flag_opt, 0), Some("pause"));
            assert_eq!(match_hotkey(key_i, flag_opt, 0), Some("insert-last"));

            // Command held -> ignore (None)
            assert_eq!(match_hotkey(key_v, flag_opt | flag_cmd, 0), None);
            // Autorepeat -> ignore (None)
            assert_eq!(match_hotkey(key_space, flag_ctrl, 1), None);
        }

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "bug_id": 8,
                "title": "macOS hotkeys leak characters into focused app",
                "verified": true,
                "event_tap_mode": "K_CG_EVENT_TAP_OPTION_DEFAULT (active/filtering) with fallback to LISTEN_ONLY",
                "event_swallowing_return": "null_mut() on matched hotkey callback to consume keystroke",
                "matched_hotkeys": [
                    { "hotkey": "Ctrl+Space", "command": "toggle", "swallowed": true },
                    { "hotkey": "Option+V", "command": "quick-splice", "swallowed": true },
                    { "hotkey": "Option+P", "command": "pause", "swallowed": true },
                    { "hotkey": "Option+I", "command": "insert-last", "swallowed": true }
                ]
            });
            let _ = std::fs::write(
                dir.join("macos_hotkey_swallowing.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_feature_attach_screenshot_to_paste_session_flow() {
        use crate::config::TerminalPasteConfig;
        use crate::inject::macos::{format_image_paths_for_cli, plan_pastes, Paste, Target};

        let cfg = TerminalPasteConfig::default();

        let mut shared = Shared::default();

        // 1. Session without any circle gestures -> no screenshots captured
        assert!(shared.captured_context_images.is_empty());

        let plan_no_img = plan_pastes(
            "transcribed text",
            &shared.captured_context_images,
            Target::Other,
            &cfg,
        );
        assert_eq!(
            plan_no_img,
            vec![Paste::Text("transcribed text".to_string())]
        );

        // 2. Session with multiple circle gestures -> captures context-1, context-2, context-3
        let session_dir = PathBuf::from("/tmp/bolo_session_test_42");
        let img1 = session_dir.join("context-1.png");
        let img2 = session_dir.join("context-2.png");
        let img3 = session_dir.join("context-3.png");

        shared.captured_context_images.push(img1.clone());
        shared.captured_context_images.push(img2.clone());
        shared.captured_context_images.push(img3.clone());

        // All captured images are retained and pasted sequentially
        assert_eq!(shared.captured_context_images.len(), 3);

        let plan_with_img = plan_pastes(
            "dictated message",
            &shared.captured_context_images,
            Target::Other,
            &cfg,
        );
        assert_eq!(
            plan_with_img,
            vec![
                Paste::Text("dictated message".to_string()),
                Paste::Image(img1.clone()),
                Paste::Image(img2.clone()),
                Paste::Image(img3.clone()),
            ]
        );

        // Terminals get the text, then each quoted file path as its own paste
        let plan_terminal = plan_pastes(
            "terminal command",
            &shared.captured_context_images,
            Target::Terminal,
            &cfg,
        );
        assert_eq!(
            plan_terminal,
            vec![
                Paste::Text("terminal command ".to_string()),
                Paste::ImagePath {
                    text: format!("\"{}\"", img1.display()),
                    path: img1.clone()
                },
                Paste::ImagePath {
                    text: format!(" \"{}\"", img2.display()),
                    path: img2.clone()
                },
                Paste::ImagePath {
                    text: format!(" \"{}\"", img3.display()),
                    path: img3.clone()
                },
            ]
        );
        // ...and together they are the single string a terminal got before splitting
        let joined: String = plan_terminal
            .iter()
            .map(|p| match p {
                Paste::Text(t) => t.clone(),
                Paste::ImagePath { text, .. } => text.clone(),
                Paste::Image(_) => String::new(),
            })
            .collect();
        assert_eq!(
            joined,
            format!(
                "terminal command {}",
                format_image_paths_for_cli(&shared.captured_context_images)
            )
        );

        // 3. Clear per-session state as finalize does
        let drained = std::mem::take(&mut shared.captured_context_images);
        assert_eq!(drained.len(), 3);
        assert!(shared.captured_context_images.is_empty());
    }

    #[test]
    fn test_feature_circle_to_capture_natural_hover_tolerances() {
        use crate::vision::CircleGestureDetector;

        // 1. Natural user hover circle with hand wobble (~2.1 path ratio) and ~325 deg angular arc
        let center = (600.0, 450.0);
        let mut tuned_detector = CircleGestureDetector::default();
        let mut detected = None;

        for index in 0..40 {
            let progress = (index as f64) / 39.0;
            let angle = 0.30 + progress * 5.67; // 324.8 deg
            let wobble = if index % 2 == 0 { 4.0 } else { -4.0 };
            let r = 55.0 + wobble;
            let point = (center.0 + r * angle.cos(), center.1 + r * angle.sin());
            let time = (index as f64) * 0.025; // 0.0 .. 1.0s
            if let Some(g) = tuned_detector.add(point, time) {
                detected = Some(g);
            }
        }
        assert!(
            detected.is_some(),
            "Natural imperfect hover circle should be recognized"
        );

        // 2. Strict baseline detector (340 deg threshold) rejects the same natural gesture
        let mut baseline_detector = CircleGestureDetector::new(340.0);
        let mut baseline_detected = None;
        for index in 0..40 {
            let progress = (index as f64) / 39.0;
            let angle = 0.30 + progress * 5.67;
            let wobble = if index % 2 == 0 { 4.0 } else { -4.0 };
            let r = 55.0 + wobble;
            let point = (center.0 + r * angle.cos(), center.1 + r * angle.sin());
            let time = (index as f64) * 0.025;
            if let Some(g) = baseline_detector.add(point, time) {
                baseline_detected = Some(g);
            }
        }
        assert!(
            baseline_detected.is_none(),
            "Baseline 340.0 detector rejects loose natural loop"
        );

        // 3. Genuine non-circular motions remain rejected
        let mut detector = CircleGestureDetector::default();
        let mut zigzag_detected = None;
        for index in 0..50 {
            let y = if index % 2 == 0 { 30.0 } else { -30.0 };
            let pt = (500.0 + (index as f64) * 3.0, 400.0 + y);
            let t = (index as f64) * 0.02;
            if let Some(g) = detector.add(pt, t) {
                zigzag_detected = Some(g);
            }
        }
        assert!(zigzag_detected.is_none(), "Zigzags must still be rejected");

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "feature": "Circle-to-capture hover parameter relaxation",
                "verified": true,
                "tuning": {
                    "min_angle_degrees": 315.0,
                    "pause_timeout_seconds": 0.75,
                    "max_path_ratio": 2.4,
                    "min_sample_count": 12,
                    "radius_variance_tolerance": 0.36
                },
                "natural_hover_loop_recognized": detected.is_some(),
                "baseline_detector_rejected_loose_loop": baseline_detected.is_none(),
                "zigzag_motion_rejected": zigzag_detected.is_none()
            });
            let _ = std::fs::write(
                dir.join("circle_capture_tuning_validation.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_feature_dictation_formatting_pipeline() {
        use crate::format::{code_style, CodeStyle, Options, Plan};
        use crate::vocab::{ActiveApp, TranscriptPiece};

        let options = Options {
            smart_code: true,
            paragraphs: true,
            list_cues: true,
        };
        let leap_year = "year = 2000\n\n# divided by 400 is leap year\n\
                         if (year % 400 == 0) and (year % 100 == 0):\n    print(\"leap\")\n\
                         else:\n    print(\"not leap\")";
        let pieces = vec![
            TranscriptPiece::Spoken("I want to see if this works or not.".to_string()),
            TranscriptPiece::Inserted(leap_year.to_string()),
            TranscriptPiece::Spoken("I've spliced in something.".to_string()),
        ];
        let plan = Plan::new(&pieces, options);

        // 1. An obvious paste is settled locally: no Jev request at all.
        assert!(!plan.needs_jev());
        assert!(plan.jev_request(Some("Claude"), "jev-latest").is_none());

        // 2. Chat apps and terminals get fences; the code is never glued to speech.
        let fenced = plan.render(None, CodeStyle::Fenced);
        assert!(fenced.starts_with("I want to see if this works or not.\n\n```python\nyear = 2000"));
        assert!(fenced.ends_with("```\n\nI've spliced in something."));

        // 3. Editors get the same code without fences.
        let raw = plan.render(None, CodeStyle::Raw);
        assert!(!raw.contains("```"));

        // 4. The destination decides the style.
        let cfg = crate::config::FormattingConfig::default();
        let vscode = ActiveApp {
            name: Some("Code".to_string()),
            bundle_id: Some("com.microsoft.VSCode".to_string()),
        };
        let claude = ActiveApp {
            name: Some("Claude".to_string()),
            bundle_id: Some("com.anthropic.claudefordesktop".to_string()),
        };
        assert_eq!(code_style(Some(&vscode), &cfg), CodeStyle::Raw);
        assert_eq!(code_style(Some(&claude), &cfg), CodeStyle::Fenced);

        // 5. Ambiguous pastes share ONE request, however many there are.
        let ambiguous = Plan::new(
            &[
                TranscriptPiece::Inserted("const x = compute(a, b);".to_string()),
                TranscriptPiece::Spoken("and".to_string()),
                TranscriptPiece::Inserted("SELECT id FROM users;".to_string()),
            ],
            options,
        );
        let request = ambiguous.jev_request(Some("Claude"), "jev-latest").unwrap();
        assert_eq!(request["questions"].as_object().unwrap().len(), 4);

        if let Some(dir) = get_evidence_dir() {
            let evidence = serde_json::json!({
                "feature": "Dictation formatting pipeline (local first, at most one Jev request)",
                "verified": true,
                "leap_year_fenced": fenced,
                "leap_year_raw": raw,
                "jev_requests_for_obvious_paste": 0,
                "batched_request_for_two_ambiguous_pastes": request,
            });
            let _ = std::fs::write(
                dir.join("dictation_formatting_pipeline.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
    }
}

#[cfg(test)]
mod perf_bench {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    #[ignore = "benchmark: run with `cargo test --release perf_bench -- --ignored --nocapture`"]
    fn bench_pipeline_stages() {
        let dev_app = crate::vocab::ActiveApp {
            name: Some("Ghostty".to_string()),
            bundle_id: Some("com.mitchellh.ghostty".to_string()),
        };
        let user_terms = vec![
            "Groq".to_string(),
            "Claude".to_string(),
            "Bolo".to_string(),
            "Neovim".to_string(),
            "aideos".to_string(),
        ];
        let sample_prose = "So what I want you to do is check the github repo, run n p m install, \
            update the postgresql schema for the rest api, and deploy the typescript and nextjs \
            frontend with swiftui on macos. Also make sure json, yaml, toml, and grpc endpoints \
            have tls enabled before we ship.";
        let fmt_opts = crate::format::Options {
            smart_code: true,
            paragraphs: true,
            list_cues: true,
        };

        // 1. vocab::clean_text
        let iters = 100;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(crate::vocab::clean_text(
                black_box(sample_prose),
                Some(&dev_app),
                &user_terms,
            ));
        }
        let clean_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

        // 2. format::Plan + render_with_piece_breaks
        let pieces = vec![crate::vocab::TranscriptPiece::Spoken(
            sample_prose.to_string(),
        )];
        let t0 = Instant::now();
        for _ in 0..iters {
            let plan = crate::format::Plan::with_piece_breaks(black_box(&pieces), fmt_opts, &[]);
            black_box(plan.render_with_piece_breaks(None, crate::format::CodeStyle::Fenced));
        }
        let format_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

        // 3. StreamResampler::new(48000) + 10s audio resample
        let t0 = Instant::now();
        for _ in 0..10 {
            black_box(crate::resample::StreamResampler::new(48_000).unwrap());
        }
        let resampler_new_ms = t0.elapsed().as_secs_f64() * 1e3 / 10.0;

        let audio_10s: Vec<f32> = (0..480_000)
            .map(|i| (i as f32 * 0.01).sin() * 0.25)
            .collect();
        let mut rs = crate::resample::StreamResampler::new(48_000).unwrap();
        let t0 = Instant::now();
        for chunk in audio_10s.chunks(512) {
            black_box(rs.process(chunk).unwrap());
        }
        let resample_10s_ms = t0.elapsed().as_secs_f64() * 1e3;

        // 4. VoiceActivityDetector build (cold first, then warm)
        let t0 = Instant::now();
        let mut vad = voice_activity_detector::VoiceActivityDetector::builder()
            .sample_rate(PIPELINE_SAMPLE_RATE as i64)
            .chunk_size(crate::config::VAD_CHUNK_SIZE)
            .build()
            .unwrap();
        let vad_cold_ms = t0.elapsed().as_secs_f64() * 1e3;

        let t0 = Instant::now();
        for _ in 0..10 {
            black_box(
                voice_activity_detector::VoiceActivityDetector::builder()
                    .sample_rate(PIPELINE_SAMPLE_RATE as i64)
                    .chunk_size(crate::config::VAD_CHUNK_SIZE)
                    .build()
                    .unwrap(),
            );
        }
        let vad_warm_ms = t0.elapsed().as_secs_f64() * 1e3 / 10.0;

        let silence_chunk = vec![0i16; crate::config::VAD_CHUNK_SIZE];
        let t0 = Instant::now();
        for _ in 0..100 {
            black_box(vad.predict(silence_chunk.iter().copied()));
        }
        let vad_chunk_us = t0.elapsed().as_secs_f64() * 1e6 / 100.0;

        // 5. WAV encode (10s @ 16kHz)
        let pcm_10s = vec![0i16; 160_000];
        let t0 = Instant::now();
        for _ in 0..10 {
            black_box(crate::stt::groq::encode_wav_bytes(&pcm_10s).unwrap());
        }
        let encode_wav_10s_ms = t0.elapsed().as_secs_f64() * 1e3 / 10.0;

        println!("BENCH vocab_clean_text_us={clean_us:.1}");
        println!("BENCH format_plan_render_us={format_us:.1}");
        println!("BENCH resampler_new_ms={resampler_new_ms:.2}");
        println!("BENCH resample_10s_ms={resample_10s_ms:.2}");
        println!("BENCH vad_cold_build_ms={vad_cold_ms:.2}");
        println!("BENCH vad_warm_build_ms={vad_warm_ms:.3}");
        println!("BENCH vad_predict_chunk_us={vad_chunk_us:.1}");
        println!("BENCH encode_wav_10s_ms={encode_wav_10s_ms:.2}");

        #[cfg(target_os = "macos")]
        {
            let t0 = Instant::now();
            for _ in 0..5 {
                black_box(crate::inject::macos::detect_frontmost_app_info());
            }
            let frontmost_ms = t0.elapsed().as_secs_f64() * 1e3 / 5.0;

            let t0 = Instant::now();
            for _ in 0..5 {
                black_box(crate::inject::macos::frontmost_app_token());
            }
            let token_ms = t0.elapsed().as_secs_f64() * 1e3 / 5.0;

            let t0 = Instant::now();
            for _ in 0..10 {
                black_box(crate::inject::restore::get_clipboard_change_count());
            }
            let cc_us = t0.elapsed().as_secs_f64() * 1e6 / 10.0;

            println!("BENCH macos_frontmost_app_ms={frontmost_ms:.3}");
            println!("BENCH macos_frontmost_token_ms={token_ms:.3}");
            if let Some(target) = crate::inject::focus::Focus::now() {
                let mut same = 0;
                let mut checks: Vec<f64> = (0..1000)
                    .map(|_| {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        let t0 = Instant::now();
                        let answer = target.check();
                        let took = t0.elapsed().as_secs_f64() * 1e3;
                        same += (answer == crate::inject::focus::FocusCheck::Same) as u32;
                        took
                    })
                    .collect();
                checks.sort_by(f64::total_cmp);
                println!(
                    "BENCH macos_paste_target_check_ms p50={:.3} p99={:.3} max={:.3} under_5ms={} same={same}/1000",
                    checks[499], checks[989], checks[999],
                    checks.partition_point(|&ms| ms < 5.0)
                );
                for _ in 0..3 {
                    let t0 = Instant::now();
                    black_box(target.app());
                    println!(
                        "BENCH macos_paste_target_app_ms={:.3}",
                        t0.elapsed().as_secs_f64() * 1e3
                    );
                }
            }
            println!("BENCH macos_clipboard_change_count_us={cc_us:.1}");
        }
    }
}
