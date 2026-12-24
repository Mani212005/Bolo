//! Live words: what the user is saying, shown in the pill while they speak.
//!
//! They are a preview only. They are never pasted, saved, logged or used for
//! the final text, which is transcribed from the whole recording as before.
//!
//! The words come from `bolo-live` (src/ui/BoloLive.swift): Apple's on-device
//! speech recognition in a process of its own, started for each dictation and
//! killed when the recording stops. Without the helper, the permission or a
//! pill to show them there are no live words, and dictation does not notice:
//! all the audio thread does is put a copy of a chunk in a queue.

use crate::daemon::Phase;
use crate::events::{Event, EventHub};
use crossbeam_channel::{Receiver, Sender};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const HELPER: &str = "bolo-live";
/// Chunks (32 ms each) the helper may fall behind before new ones are dropped.
const BACKLOG: usize = 500;

enum Msg {
    /// A phase, and how many dictations had ended by then.
    Phase(Phase, u64),
    Heard(Vec<i16>),
}

/// Handle to the live words thread; `Live::default()` does nothing.
#[derive(Default)]
pub struct Live {
    tx: Option<Sender<Msg>>,
    helper: Option<PathBuf>,
    ended: Arc<AtomicU64>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Live {
    pub fn spawn(hub: EventHub, helper: Option<PathBuf>) -> Self {
        let Some(helper) = helper else {
            return Self::default();
        };
        // Unbounded, so that a phase change is never lost; `hear` keeps it short.
        let (tx, rx) = crossbeam_channel::unbounded();
        let live = Self {
            tx: Some(tx),
            helper: Some(helper.clone()),
            ..Self::default()
        };
        let session = Session {
            hub,
            helper,
            ended: Arc::clone(&live.ended),
            child: Arc::clone(&live.child),
        };
        std::thread::spawn(move || session.run(&rx));
        live
    }

    /// Lets macOS ask for the permission now, while nobody is dictating: a
    /// prompt in the middle of a dictation would take the keyboard away. macOS
    /// asks only once; after that this does nothing.
    pub fn ask_permission(&self) {
        let Some(helper) = self.helper.clone() else {
            return;
        };
        std::thread::spawn(move || {
            let answer = Command::new(&helper)
                .arg("--ask")
                .stdin(Stdio::null())
                .output();
            match answer {
                Ok(out) if out.stdout.starts_with(b"allowed") => {}
                Ok(_) => eprintln!(
                    "[live]    no live words: allow \"{HELPER}\" in System Settings > Privacy & Security > Speech Recognition"
                ),
                Err(e) => eprintln!("[live]    cannot run {}: {e}", helper.display()),
            }
        });
    }

    /// Follows the daemon's phase. Never waits for the helper.
    pub fn phase(&self, phase: Phase) {
        let Some(tx) = &self.tx else { return };
        if !matches!(phase, Phase::Recording | Phase::Paused) {
            // The final transcription gets the machine to itself at once.
            self.ended.fetch_add(1, Ordering::SeqCst);
            kill(&self.child);
        }
        let _ = tx.send(Msg::Phase(phase, self.ended.load(Ordering::SeqCst)));
    }

    /// One chunk from the microphone. Never waits: when the helper is far
    /// behind the chunk is dropped, and only the preview is poorer for it.
    pub fn hear(&self, chunk: &[i16]) {
        if let Some(tx) = &self.tx {
            if tx.len() < BACKLOG {
                let _ = tx.send(Msg::Heard(chunk.to_vec()));
            }
        }
    }
}

fn kill(child: &Mutex<Option<Child>>) {
    if let Some(child) = child.lock().unwrap().as_mut() {
        let _ = child.kill();
    }
}

struct Session {
    hub: EventHub,
    helper: PathBuf,
    ended: Arc<AtomicU64>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Session {
    fn run(&self, rx: &Receiver<Msg>) {
        let mut ears = None;
        for msg in rx {
            match msg {
                Msg::Phase(Phase::Recording, dictation) => {
                    if ears.is_none() && self.hub.pill_visible() && self.hub.pill().live_words {
                        ears = self.listen(dictation);
                    }
                }
                Msg::Phase(Phase::Paused, _) => {}
                Msg::Phase(..) => {
                    ears = None;
                    self.reap();
                }
                Msg::Heard(chunk) => {
                    let Some(pipe) = &mut ears else { continue };
                    let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                    if pipe.write_all(&bytes).is_err() {
                        ears = None; // the helper is gone: no live words this time
                    }
                }
            }
        }
    }

    /// Starts the helper for one dictation and returns where to send its audio.
    fn listen(&self, dictation: u64) -> Option<std::process::ChildStdin> {
        let started = Command::new(&self.helper)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn();
        let mut child = match started {
            Ok(child) => child,
            Err(e) => {
                eprintln!("[live]    cannot start {}: {e}", self.helper.display());
                return None;
            }
        };
        let (stdin, stdout) = (child.stdin.take()?, child.stdout.take()?);
        *self.child.lock().unwrap() = Some(child);
        if self.ended.load(Ordering::SeqCst) != dictation {
            kill(&self.child); // it stopped before the helper was there to be killed
        }
        let (hub, ended) = (self.hub.clone(), Arc::clone(&self.ended));
        std::thread::spawn(move || {
            show(stdout, &hub, || ended.load(Ordering::SeqCst) == dictation);
        });
        Some(stdin)
    }

    fn reap(&self) {
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Publishes the words as the helper reports them.
fn show(stdout: ChildStdout, hub: &EventHub, current: impl Fn() -> bool) {
    let started = Instant::now();
    let (mut said, mut shown) = (Said::default(), String::new());
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(heard) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        said.hear(
            heard["text"].as_str().unwrap_or_default(),
            heard["ended"].as_bool().unwrap_or_default(),
        );
        let words = said.words();
        if words == shown {
            continue;
        }
        if !current() {
            return;
        }
        if shown.is_empty() {
            eprintln!(
                "[live]    first words {} ms after the helper started",
                started.elapsed().as_millis()
            );
        }
        shown = words;
        hub.publish(Event::Words(shown.clone()));
    }
}

/// Puts the whole dictation together. The recogniser reports only the stretch
/// of speech it is on, again and again as it corrects itself, and starts from
/// nothing after a pause.
#[derive(Default)]
struct Said {
    before: String,
    /// The stretch that just ended. It may still be corrected.
    last: String,
    now: String,
}

impl Said {
    fn hear(&mut self, text: &str, ended: bool) {
        let text = text.trim();
        if text.is_empty() {
            return; // a stumble takes nothing back
        }
        if self.now.is_empty() {
            if same_start(&self.last, text) && count(text) >= count(&self.last) {
                self.last.clear(); // the ended stretch again, corrected
            }
        } else if count(text) * 2 <= count(&self.now) && !same_start(&self.now, text) {
            // A new stretch, though nobody said that the old one ended.
            join(&mut self.before, &std::mem::take(&mut self.last));
            self.last = std::mem::take(&mut self.now);
        }
        if ended {
            join(&mut self.before, &std::mem::take(&mut self.last));
            self.last = text.to_string();
            self.now.clear();
        } else {
            self.now = text.to_string();
        }
    }

    fn words(&self) -> String {
        let mut words = self.before.clone();
        join(&mut words, &self.last);
        join(&mut words, &self.now);
        words
    }
}

fn count(text: &str) -> usize {
    text.split_whitespace().count()
}

fn same_start(a: &str, b: &str) -> bool {
    let first = |text: &str| text.split_whitespace().next().map(str::to_lowercase);
    first(a).is_some() && first(a) == first(b)
}

fn join(text: &mut String, more: &str) {
    if !text.is_empty() && !more.is_empty() {
        text.push(' ');
    }
    text.push_str(more);
}

/// `bolo-live` next to the running `bolo`, else on PATH; none off macOS.
pub fn locate() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        crate::pill::locate(HELPER)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PillConfig, PillStyle};
    use crate::events::testing::{connection, next};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    fn said(heard: &[(&str, bool)]) -> String {
        let mut said = Said::default();
        for (text, ended) in heard {
            said.hear(text, *ended);
        }
        said.words()
    }

    #[test]
    fn words_correct_themselves() {
        assert_eq!(
            said(&[
                ("open", false),
                ("open whisper key", false),
                ("Open Whisper keyboard", false)
            ]),
            "Open Whisper keyboard"
        );
        assert_eq!(said(&[("hello there", false), ("", false)]), "hello there");
    }

    #[test]
    fn a_new_stretch_goes_on_after_the_old_one() {
        assert_eq!(
            said(&[
                ("first part", false),
                ("First part.", true),
                ("and", false),
                ("and more", false)
            ]),
            "First part. and more"
        );
        // The end of a stretch was not reported.
        assert_eq!(
            said(&[
                ("one two three four", false),
                ("five", false),
                ("five six", false)
            ]),
            "one two three four five six"
        );
    }

    #[test]
    fn an_ended_stretch_reported_twice_is_there_once() {
        assert_eq!(
            said(&[("hello there", true), ("Hello there", true)]),
            "Hello there"
        );
        assert_eq!(
            said(&[("hello", true), ("Hello there", false)]),
            "Hello there"
        );
    }

    #[test]
    fn a_big_correction_is_not_a_new_stretch() {
        assert_eq!(
            said(&[("so the the the plan", false), ("So the", false)]),
            "So the"
        );
    }

    /// A hub with a pill connected, and a stand-in for the helper.
    fn lab(
        name: &str,
        script: &str,
        live_words: bool,
    ) -> (EventHub, Receiver<serde_json::Value>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("bolo-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join(HELPER);
        std::fs::write(
            &helper,
            format!("#!/bin/sh\ncd '{}'\n{script}\n", dir.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hub = EventHub::spawn(PillConfig {
            style: PillStyle::Small,
            show_when_idle: true,
            live_words,
        });
        let (hub_end, rx) = connection();
        hub.subscribe_pill(hub_end);
        next(&rx);
        while !hub.pill_visible() {
            std::thread::sleep(Duration::from_millis(5));
        }
        hub.attach_live(Live::spawn(hub.clone(), Some(helper)));
        (hub, rx, dir)
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn words(rx: &Receiver<serde_json::Value>) -> Option<String> {
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
            if event["type"] == "words" {
                return Some(event["text"].as_str().unwrap().to_string());
            }
        }
        None
    }

    fn alive(dir: &Path) -> bool {
        let pid: i32 = std::fs::read_to_string(dir.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn the_pill_gets_the_words_and_the_helper_dies_with_the_recording() {
        // Answers once it has heard one chunk.
        let (hub, rx, dir) = lab(
            "words",
            r#"echo $$ > pid; head -c 1024 > heard; echo '{"text":"hello there","ended":false}'; exec cat > /dev/null"#,
            true,
        );
        hub.publish(Event::Phase(Phase::Recording));
        hub.hear(&[7; 512], true);
        assert_eq!(words(&rx).unwrap(), "hello there");
        assert_eq!(
            std::fs::read(dir.join("heard")).unwrap(),
            7i16.to_le_bytes().repeat(512)
        );
        // A pause keeps it, for the words after the pause.
        hub.publish(Event::Phase(Phase::Paused));
        hub.publish(Event::Phase(Phase::Recording));
        std::thread::sleep(Duration::from_millis(100));
        assert!(alive(&dir));
        hub.publish(Event::Phase(Phase::Processing));
        until("the helper is gone", || !alive(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_helper_that_hangs_or_dies_holds_nothing_up() {
        for script in ["echo $$ > pid; exec sleep 60", "echo $$ > pid; exit 1"] {
            let (hub, _rx, dir) = lab("hangs", script, true);
            hub.publish(Event::Phase(Phase::Recording));
            until("the helper runs", || dir.join("pid").exists());
            let start = Instant::now();
            for _ in 0..BACKLOG * 4 {
                hub.hear(&[0; 512], true);
            }
            hub.publish(Event::Phase(Phase::Processing));
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "the audio thread waited"
            );
            until("the helper is gone", || !alive(&dir));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn switched_off_nothing_is_started() {
        let (hub, _rx, dir) = lab("off", "echo $$ > pid", false);
        hub.publish(Event::Phase(Phase::Recording));
        hub.hear(&[0; 512], true);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!dir.join("pid").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
