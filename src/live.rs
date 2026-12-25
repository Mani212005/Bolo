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

use crate::cursor::Cursor;
use crate::daemon::Phase;
use crate::events::{Event, EventHub};
use crossbeam_channel::{Receiver, Sender};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELPER: &str = "Bolo Live Words.app/Contents/MacOS/bolo-live";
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
    draft: Arc<Mutex<Draft>>,
    cursor: Cursor,
    hub: Option<EventHub>,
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
            cursor: Cursor::spawn(hub.clone()),
            hub: Some(hub.clone()),
            ..Self::default()
        };
        let session = Session {
            hub,
            helper,
            ended: Arc::clone(&live.ended),
            child: Arc::clone(&live.child),
            draft: Arc::clone(&live.draft),
            cursor: live.cursor.clone(),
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
                    "[live]    no live words: allow \"Bolo Live Words\" in System Settings > Privacy & Security > Speech Recognition"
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
        self.cursor.phase(phase);
        let _ = tx.send(Msg::Phase(phase, self.ended.load(Ordering::SeqCst)));
    }

    pub fn cursor(&self) -> &Cursor {
        &self.cursor
    }

    /// The user pasted `text` into the dictation: it shows among the words.
    pub fn paste(&self, text: &str) {
        if let Some(hub) = &self.hub {
            let mut draft = self.draft.lock().unwrap();
            if draft.open {
                draft.paste(text, Instant::now());
                draft.publish(hub);
            }
        }
    }

    /// The final text is about to be pasted where the words are.
    pub fn make_way(&self) {
        self.draft.lock().unwrap().open = false;
        if let (true, Some(hub)) = (self.cursor.end(), &self.hub) {
            hub.publish(Event::Words(String::new()));
        }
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
    draft: Arc<Mutex<Draft>>,
    cursor: Cursor,
}

impl Session {
    fn run(&self, rx: &Receiver<Msg>) {
        let mut ears = None;
        // The dictation that still needs its helper.
        let (mut waiting, mut started) = (None, None);
        for msg in rx {
            match msg {
                Msg::Phase(Phase::Recording, dictation) => {
                    if started != Some(dictation) {
                        waiting = Some(dictation);
                    }
                }
                Msg::Phase(Phase::Paused, _) => {}
                Msg::Phase(..) => {
                    waiting = None;
                    ears = None;
                    self.reap();
                }
                Msg::Heard(chunk) => {
                    // Asked again at every chunk: a pill that was just installed
                    // can take seconds to appear.
                    if waiting.is_some() && self.hub.pill_visible() && self.hub.pill().live_words {
                        started = waiting.take();
                        ears = started.and_then(|dictation| self.listen(dictation));
                    }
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
        *self.draft.lock().unwrap() = Draft {
            open: true,
            ..Draft::default()
        };
        self.cursor.begin();
        let (hub, ended) = (self.hub.clone(), Arc::clone(&self.ended));
        let (draft, cursor) = (Arc::clone(&self.draft), self.cursor.clone());
        std::thread::spawn(move || {
            show(stdout, &hub, &draft, &cursor, || {
                ended.load(Ordering::SeqCst) == dictation
            });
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
fn show(
    stdout: ChildStdout,
    hub: &EventHub,
    draft: &Mutex<Draft>,
    cursor: &Cursor,
    current: impl Fn() -> bool,
) {
    let started = Instant::now();
    let mut first = true;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(heard) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let mut draft = draft.lock().unwrap();
        if !current() {
            return;
        }
        draft.hear(
            heard["text"].as_str().unwrap_or_default(),
            heard["ended"].as_bool().unwrap_or_default(),
            Instant::now(),
        );
        if first && !draft.said.words().is_empty() {
            first = false;
            cursor.first_words();
            eprintln!(
                "[live]    first words {} ms after the helper started",
                started.elapsed().as_millis()
            );
        }
        draft.publish(hub);
    }
}

/// The words so far, with what the user pasted among them.
#[derive(Default)]
struct Draft {
    /// Between the start of a dictation and its paste.
    open: bool,
    said: Said,
    pasted: Vec<Pasted>,
    shown: String,
}

struct Pasted {
    text: String,
    when: Instant,
    /// How many words were said before it, once that is known.
    after: Option<usize>,
}

impl Draft {
    /// Words show up this long after they are said: those that appear sooner
    /// after a paste were said before it.
    const LAG: Duration = Duration::from_millis(500);
    /// Longer pastes are shortened in the preview.
    const LONG: usize = 80;

    fn hear(&mut self, text: &str, ended: bool, now: Instant) {
        let before = count(&self.said.words());
        for pasted in &mut self.pasted {
            if pasted.after.is_none() && now.duration_since(pasted.when) > Self::LAG {
                pasted.after = Some(before);
            }
        }
        self.said.hear(text, ended);
    }

    fn paste(&mut self, text: &str, when: Instant) {
        let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.chars().count() > Self::LONG {
            text = text
                .chars()
                .take(Self::LONG - 1)
                .chain(['\u{2026}'])
                .collect();
        }
        self.pasted.push(Pasted {
            text,
            when,
            after: None,
        });
    }

    fn words(&self) -> String {
        let said = self.said.words();
        let mut said = said.split_whitespace();
        let (mut words, mut taken) = (Vec::new(), 0);
        for pasted in &self.pasted {
            let before = pasted.after.unwrap_or(usize::MAX).saturating_sub(taken);
            let from = words.len();
            words.extend(said.by_ref().take(before));
            taken += words.len() - from;
            words.push(&pasted.text);
        }
        words.extend(said);
        words.join(" ")
    }

    fn publish(&mut self, hub: &EventHub) {
        let words = self.words();
        if self.open && words != self.shown {
            self.shown = words;
            hub.publish(Event::Words(self.shown.clone()));
        }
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

/// The helper in its app bundle next to the running `bolo`; none off macOS.
pub fn locate() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let bolo = std::env::current_exe().ok()?.canonicalize().ok()?;
    let helper = bolo.with_file_name(HELPER);
    if !helper.is_file() {
        eprintln!("[live]    no {}: no live words", helper.display());
        return None;
    }
    Some(helper)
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

    #[test]
    fn a_pasted_link_stays_between_the_words_said_around_it() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut draft = Draft::default();
        draft.hear("have a look", false, t);
        draft.paste(" https://a.example/x\n", t);
        assert_eq!(draft.words(), "have a look https://a.example/x");
        // Said before the paste, but recognised only now.
        draft.hear("have a look at", false, t + ms(300));
        assert_eq!(draft.words(), "have a look at https://a.example/x");
        draft.hear("have a look at and tell", false, t + ms(900));
        draft.hear("Have a look at and tell me", true, t + ms(1200));
        assert_eq!(
            draft.words(),
            "Have a look at https://a.example/x and tell me"
        );
        draft.paste("two", t + ms(3000));
        draft.hear("what", false, t + ms(4000));
        assert_eq!(
            draft.words(),
            "Have a look at https://a.example/x and tell me two what"
        );
    }

    #[test]
    fn a_link_can_come_before_any_words_and_a_long_paste_is_shortened() {
        let t = Instant::now();
        let mut draft = Draft::default();
        draft.paste("link", t);
        assert_eq!(draft.words(), "link");
        draft.hear("is broken", false, t + Duration::from_secs(1));
        assert_eq!(draft.words(), "link is broken");
        draft.paste(&"long ".repeat(100), t);
        assert!(draft.words().chars().count() < 100);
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
        let helper = dir.join("bolo-live");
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
    fn a_pill_that_appears_late_still_gets_the_words() {
        // The first start of a newly installed pill can take seconds.
        let (hub, _rx, dir) = lab(
            "late",
            r#"echo x >> starts; echo '{"text":"hello there","ended":false}'; exec cat > /dev/null"#,
            true,
        );
        let pill = hub.pill();
        hub.set_pill(PillConfig {
            style: PillStyle::Hidden,
            ..pill.clone()
        });
        hub.publish(Event::Phase(Phase::Recording));
        hub.hear(&[0; 512], true);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("starts").exists(), "nothing could show them yet");
        hub.set_pill(pill);
        until("the helper runs", || {
            hub.hear(&[0; 512], true);
            dir.join("starts").exists()
        });
        // Once for a dictation, however long it is.
        hub.publish(Event::Phase(Phase::Paused));
        hub.publish(Event::Phase(Phase::Recording));
        hub.hear(&[0; 512], true);
        std::thread::sleep(Duration::from_millis(200));
        let starts = std::fs::read_to_string(dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1);
        hub.publish(Event::Phase(Phase::Idle));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_helper_that_hangs_or_dies_holds_nothing_up() {
        for script in ["echo $$ > pid; exec sleep 60", "echo $$ > pid; exit 1"] {
            let (hub, _rx, dir) = lab("hangs", script, true);
            hub.publish(Event::Phase(Phase::Recording));
            hub.hear(&[0; 512], true);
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

    /// Plays recordings at their own pace through the real helper, then makes
    /// the final text, once with live words and once without, in turns first.
    /// Whisper is not always of one mind about unclear speech, so the last
    /// column tells whether it agrees with itself without live words. Prints
    /// numbers only, never what was said.
    ///
    ///   BOLO_LIVE_HELPER=".../Bolo Live Words.app/Contents/MacOS/bolo-live" \
    ///     BOLO_LIVE_SAMPLES=dir BOLO_LIVE_MODEL=small.en \
    ///     cargo test live_words_bench -- --ignored --nocapture
    ///
    /// `dir` holds 16 kHz mono 16-bit WAV files.
    #[test]
    #[ignore = "benchmark: needs BOLO_LIVE_HELPER, BOLO_LIVE_SAMPLES and the permission"]
    fn live_words_bench() {
        use crate::config::{WhisperConfig, VAD_CHUNK_SIZE};
        use crate::stt::{whisper::WhisperStt, SttProvider};
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let stt = WhisperStt::new(
            &WhisperConfig {
                model: var("BOLO_LIVE_MODEL"),
            },
            "en",
        )
        .unwrap();
        let final_text = |wav: &[u8]| {
            let start = Instant::now();
            let text = runtime.block_on(stt.transcribe(wav)).unwrap().text;
            (text, start.elapsed().as_millis())
        };
        let hub = EventHub::spawn(PillConfig {
            style: PillStyle::Small,
            show_when_idle: true,
            live_words: true,
        });
        let (hub_end, rx) = connection();
        hub.subscribe_pill(hub_end);
        until("the pill is there", || hub.pill_visible());
        hub.attach_live(Live::spawn(
            hub.clone(),
            Some(var("BOLO_LIVE_HELPER").into()),
        ));
        let mut vad = crate::vad::EndpointerResources::new().unwrap();
        let mut files: Vec<_> = std::fs::read_dir(var("BOLO_LIVE_SAMPLES"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "wav"))
            .collect();
        files.sort();
        println!("| recording | seconds | first words s | longest wait s | words shown | rewritten | differs from final | final ms without | final ms with | same final | same without |");
        println!("|---|---|---|---|---|---|---|---|---|---|---|");
        for (turn, path) in files.into_iter().enumerate() {
            let wav = std::fs::read(&path).unwrap();
            let samples: Vec<i16> = hound::WavReader::new(&wav[..])
                .unwrap()
                .into_samples()
                .map(Result::unwrap)
                .collect();
            let (before, _) = final_text(&wav);
            let speech = vad.speech_chunks(&samples);
            let chunk_s = VAD_CHUNK_SIZE as f64 / 16_000.0;
            let onset = speech.iter().position(|&s| s).unwrap_or(0) as f64 * chunk_s;
            let play = |live_words: bool| {
                hub.set_pill(PillConfig {
                    live_words,
                    ..hub.pill()
                });
                std::thread::sleep(Duration::from_secs(1));
                while rx.try_recv().is_ok() {}
                let start = Instant::now();
                hub.publish(Event::Phase(Phase::Recording));
                let mut seen: Vec<(f64, Vec<String>)> = Vec::new();
                let mut listen = |until: f64| loop {
                    let now = start.elapsed().as_secs_f64();
                    let Ok(event) =
                        rx.recv_timeout(Duration::from_secs_f64((until - now).max(0.0)))
                    else {
                        break;
                    };
                    if event["type"] == "words" {
                        let words = event["text"].as_str().unwrap().split_whitespace();
                        seen.push((
                            start.elapsed().as_secs_f64(),
                            words.map(String::from).collect(),
                        ));
                    }
                };
                for (i, chunk) in samples.chunks_exact(VAD_CHUNK_SIZE).enumerate() {
                    listen((i + 1) as f64 * chunk_s);
                    hub.hear(chunk, speech[i]);
                }
                hub.publish(Event::Phase(Phase::Processing));
                let (text, ms) = final_text(&wav);
                hub.publish(Event::Phase(Phase::Idle));
                (seen, text, ms)
            };
            let live_first = turn % 2 == 0;
            let first = play(live_first);
            let second = play(!live_first);
            let ((seen, with, with_ms), (_, plain, plain_ms)) = if live_first {
                (first, second)
            } else {
                (second, first)
            };
            let yes = |same: bool| if same { "yes" } else { "no" };

            let mut rewritten = 0;
            for pair in seen.windows(2) {
                let same = pair[0].1.iter().zip(&pair[1].1).take_while(|(a, b)| a == b);
                rewritten += pair[0].1.len() - same.count();
            }
            // Seconds of speech during which nothing new appeared.
            let longest = seen
                .windows(2)
                .map(|pair| {
                    let chunk = |at: f64| ((at / chunk_s) as usize).min(speech.len());
                    let heard = &speech[chunk(pair[0].0)..chunk(pair[1].0)];
                    heard.iter().filter(|&&s| s).count() as f64 * chunk_s
                })
                .fold(0.0, f64::max);
            let shown = seen.last().map_or(&[][..], |(_, words)| &words[..]);
            println!(
                "| {} | {:.0} | {} | {longest:.1} | {} | {rewritten} | {:.0}% | {plain_ms} | {with_ms} | {} | {} |",
                path.file_stem().unwrap().to_string_lossy(),
                samples.len() as f64 / 16_000.0,
                seen.first()
                    .map_or("none".into(), |(at, _)| format!("{:.2}", at - onset)),
                shown.len(),
                difference(&shown.join(" "), &with) * 100.0,
                yes(plain == with),
                yes(plain == before),
            );
        }
    }

    /// The share of words that differ, without case and punctuation.
    fn difference(a: &str, b: &str) -> f64 {
        let words = |text: &str| -> Vec<String> {
            text.to_lowercase()
                .split_whitespace()
                .map(|w| {
                    w.chars()
                        .filter(|c| c.is_alphanumeric())
                        .collect::<String>()
                })
                .filter(|w| !w.is_empty())
                .collect()
        };
        let (a, b) = (words(a), words(b));
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.iter().enumerate() {
            let mut diagonal = std::mem::replace(&mut row[0], i + 1);
            for (j, y) in b.iter().enumerate() {
                let change = diagonal + usize::from(x != y);
                diagonal = row[j + 1];
                row[j + 1] = change.min(row[j] + 1).min(diagonal + 1);
            }
        }
        row[b.len()] as f64 / a.len().max(b.len()).max(1) as f64
    }
}
