//! Parakeet TDT 0.6b v3 on the Neural Engine of Macs with Apple silicon.
//!
//! It runs in a process of its own, `bolo-parakeet` (src/stt/parakeet/main.swift),
//! which starts with Bolo and stays. It gets a recording while it is spoken, so
//! that only the end is left to do when the user stops.
//!
//! Whisper is always loaded beside it, and transcribes the whole recording
//! whenever Parakeet is not ready, fails, is too slow or hears no words.

mod model;

use crate::config::PIPELINE_SAMPLE_RATE;
use crate::stt::{has_words, SttProvider, Transcript};
use anyhow::Context;
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub use model::ensure as ensure_model;

const HELPER: &str = "bolo-parakeet";
pub const SUPPORTED: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// How long the text may take after the stop, before Whisper takes over.
const PATIENCE: Duration = Duration::from_secs(2);
/// More of it, in seconds, for scripts/parakeet-e2e on machines without a
/// Neural Engine.
const PATIENCE_VARIABLE: &str = "BOLO_PARAKEET_PATIENCE";
/// Sound that Parakeet gets only at the stop, as from a file, adds its length
/// divided by this.
const SPEED: u32 = 50;

/// Parakeet, with Whisper for everything that it does not do.
pub struct ParakeetStt {
    pub parakeet: Parakeet,
    pub whisper: Arc<dyn SttProvider>,
}

#[async_trait::async_trait]
impl SttProvider for ParakeetStt {
    async fn transcribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        self.whisper.transcribe(wav_bytes).await
    }

    async fn retranscribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        self.whisper.retranscribe(wav_bytes).await
    }

    async fn find_lost_words(
        &self,
        wav_bytes: &[u8],
        heard: Option<Transcript>,
    ) -> Option<Transcript> {
        self.whisper.find_lost_words(wav_bytes, heard).await
    }

    fn warmup(&self) {
        self.whisper.warmup();
    }

    fn unload_if_idle(&self, idle: Duration) {
        self.whisper.unload_if_idle(idle);
    }

    fn parakeet(&self) -> Option<&Parakeet> {
        Some(&self.parakeet)
    }
}

/// Handle to the helper and the thread that keeps it running.
#[derive(Clone)]
pub struct Parakeet {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    status: Status,
    /// The helper, from when it is ready until it ends.
    helper: Option<Helper>,
    /// Its process, from when it was started.
    process: Option<Arc<Mutex<Child>>>,
    last_id: u32,
    /// How often the helper ended since it last transcribed something.
    failures: u32,
}

#[derive(Clone)]
enum Status {
    /// Not on this machine.
    Unavailable(&'static str),
    Downloading(u64),
    Loading,
    Ready,
    /// It is tried again later.
    Failed(String),
    /// The user went back to Whisper.
    Off,
}

struct Helper {
    messages: Sender<Vec<u8>>,
    /// The recordings that are over, by id.
    waiting: HashMap<u32, Waiting>,
}

struct Waiting {
    answer: oneshot::Sender<Answer>,
    time: Duration,
}

/// A line from the helper.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Line {
    Ready { ms: u64 },
    Heard(Answer),
    Failed { id: u32, error: String },
}

#[derive(Deserialize, Serialize)]
struct Answer {
    id: u32,
    text: String,
    tokens: Vec<Token>,
    ms: u64,
    peak_mb: u64,
}

/// Text, start and end in seconds, and how sure the model is of it (0 to 1).
#[derive(Deserialize, Serialize)]
struct Token(String, f64, f64, f64);

/// A message to the helper: see src/stt/parakeet/main.swift.
fn message(op: &str, id: u32, samples: &[i16]) -> Vec<u8> {
    let bytes = samples.len() * 2;
    let mut message = format!("{{\"op\":\"{op}\",\"id\":{id},\"bytes\":{bytes}}}\n").into_bytes();
    message.reserve(bytes);
    message.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
    message
}

impl Parakeet {
    /// Starts the helper in the background, after downloading its model if
    /// that is not there yet.
    pub fn start() -> Self {
        match locate() {
            Ok(helper) => Self::keep(helper, ensure_model),
            Err(why) => {
                eprintln!("[parakeet] {why}");
                Self::new(Status::Unavailable(why))
            }
        }
    }

    fn new(status: Status) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    status,
                    helper: None,
                    process: None,
                    last_id: 0,
                    failures: 0,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    fn keep(
        helper: PathBuf,
        model: impl Fn(bool, &dyn Fn(u64) -> anyhow::Result<()>) -> anyhow::Result<PathBuf>
            + Send
            + 'static,
    ) -> Self {
        let parakeet = Self::new(Status::Loading);
        let keeper = parakeet.clone();
        std::thread::spawn(move || {
            while !keeper.is_off() {
                // It never got as far as a text twice: the model may be damaged.
                let suspicious = keeper.state().failures > 1;
                let ended = model(suspicious, &|percent| {
                    keeper.set(Status::Downloading(percent))
                })
                .and_then(|model| {
                    keeper.set(Status::Loading)?;
                    keeper.serve(&helper, &model)
                });
                let why = format!("{:#}", ended.expect_err("the helper only ends by failing"));
                let wait = {
                    let mut state = keeper.state();
                    state.helper = None; // whoever still waits for it goes to Whisper
                    state.failures += 1;
                    Duration::from_secs(1 << (state.failures - 1).min(8))
                };
                if keeper.set(Status::Failed(why.clone())).is_err() {
                    break;
                }
                eprintln!("[parakeet] {why}; trying again in {} s", wait.as_secs());
                std::thread::sleep(wait);
            }
        });
        parakeet
    }

    /// Runs the helper once, until it ends.
    fn serve(&self, helper: &Path, model: &Path) -> anyhow::Result<std::convert::Infallible> {
        let mut process = Command::new(helper)
            .arg(model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot start {}", helper.display()))?;
        let mut stdin = process.stdin.take().context("no way to talk to it")?;
        let stdout = process.stdout.take().context("no way to hear it")?;
        let process = Arc::new(Mutex::new(process));
        self.state().process = Some(Arc::clone(&process));
        // Unbounded: the thread with the microphone never waits for the helper.
        let (messages, to_send) = crossbeam_channel::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            for message in to_send {
                if stdin.write_all(&message).is_err() {
                    return; // it ended
                }
            }
        });
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(Line::Ready { ms }) => {
                    if self.set(Status::Ready).is_err() {
                        break;
                    }
                    eprintln!("[parakeet] ready after {ms}ms");
                    self.state().helper = Some(Helper {
                        messages: messages.clone(),
                        waiting: HashMap::new(),
                    });
                }
                Ok(Line::Heard(answer)) => {
                    let mut state = self.state();
                    state.failures = 0;
                    if let Some(waiting) = state.waiting(answer.id) {
                        let _ = waiting.answer.send(answer);
                    }
                }
                Ok(Line::Failed { id, error }) => {
                    eprintln!("[parakeet] cannot transcribe: {error}");
                    self.state().waiting(id);
                }
                // Not quoted: it may have what was said in it.
                Err(_) => eprintln!("[parakeet] ignored a line that makes no sense"),
            }
        }
        let mut process = process.lock().unwrap();
        let _ = process.kill();
        anyhow::bail!("the helper ended: {}", process.wait()?)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    /// Fails once it is turned off.
    fn set(&self, status: Status) -> anyhow::Result<()> {
        let mut state = self.state();
        anyhow::ensure!(!matches!(state.status, Status::Off), "it is turned off");
        state.status = status;
        self.shared.changed.notify_all();
        Ok(())
    }

    /// From now on Whisper does the work, also for a recording that is going
    /// on. The helper and a download end. It is back when Bolo starts again.
    pub fn turn_off(&self) {
        let mut state = self.state();
        state.status = Status::Off;
        state.helper = None;
        state.kill();
        self.shared.changed.notify_all();
    }

    fn is_off(&self) -> bool {
        matches!(self.state().status, Status::Off)
    }

    /// For commands that transcribe one file and end: waits until the helper is
    /// ready or has failed.
    pub fn wait_until_loaded(&self) {
        let loading =
            |state: &mut State| matches!(state.status, Status::Downloading(_) | Status::Loading);
        drop(self.shared.changed.wait_while(self.state(), loading));
    }

    /// What the settings page says about it.
    pub fn note(&self) -> String {
        let meanwhile = "Whisper does the work until it is ready.";
        match &self.state().status {
            Status::Unavailable(why) => format!("{why}. Whisper does the work."),
            Status::Downloading(percent) => {
                format!("Parakeet is being downloaded: {percent} %. {meanwhile}")
            }
            Status::Loading => format!("Parakeet is loading. {meanwhile}"),
            Status::Ready => "Parakeet is ready.".to_string(),
            Status::Failed(why) => format!("Parakeet does not work: {why}. {meanwhile}"),
            Status::Off => "Whisper does the work. Start Bolo again to use Parakeet.".to_string(),
        }
    }

    /// Whether the user should hear of it at once: `note` says why Whisper will
    /// do the work for more than a few seconds.
    pub fn is_far_from_ready(&self) -> bool {
        matches!(
            self.state().status,
            Status::Unavailable(_) | Status::Downloading(_) | Status::Failed(_)
        )
    }

    /// Begins a recording that is being spoken. `None`: the helper is not ready.
    pub fn listen(&self) -> Option<Recording> {
        let mut state = self.state();
        let messages = state.helper.as_ref()?.messages.clone();
        state.last_id += 1;
        Some(Recording {
            parakeet: self.clone(),
            messages,
            id: state.last_id,
            sent: 0,
            finished: false,
        })
    }

    /// Transcribes a recording that is already over. `None`: Whisper has to.
    pub async fn transcribe(&self, wav_bytes: &[u8]) -> Option<Transcript> {
        let recording = self.listen()?;
        let samples = samples(wav_bytes)?;
        recording.finish(&samples)?.transcript().await
    }
}

impl State {
    fn kill(&self) {
        if let Some(process) = &self.process {
            let _ = process.lock().unwrap().kill();
        }
    }

    fn waiting(&mut self, id: u32) -> Option<Waiting> {
        self.helper.as_mut()?.waiting.remove(&id)
    }
}

fn patience() -> Duration {
    let more = std::env::var(PATIENCE_VARIABLE).ok();
    more.and_then(|seconds| seconds.parse().ok())
        .map_or(PATIENCE, Duration::from_secs)
}

fn samples(wav_bytes: &[u8]) -> Option<Vec<i16>> {
    let reader = hound::WavReader::new(wav_bytes).ok()?;
    let spec = reader.spec();
    if spec.sample_rate != PIPELINE_SAMPLE_RATE || spec.channels != 1 || spec.bits_per_sample != 16
    {
        return None;
    }
    reader.into_samples().collect::<Result<_, _>>().ok()
}

/// A recording the helper hears while it is spoken. Dropping it cancels it.
pub struct Recording {
    parakeet: Parakeet,
    messages: Sender<Vec<u8>>,
    id: u32,
    /// How many samples the helper has.
    sent: usize,
    finished: bool,
}

impl Recording {
    /// Takes the next samples. Never waits: this runs on the thread that keeps
    /// up with the microphone.
    pub fn hear(&mut self, samples: &[i16]) {
        self.sent += samples.len();
        let _ = self.messages.send(message("audio", self.id, samples));
    }

    /// The recording is over, with these samples in all. `None`: the helper
    /// that heard it is gone.
    pub fn finish(mut self, samples: &[i16]) -> Option<Heard> {
        let rest = samples.get(self.sent..)?;
        let (sender, answer) = oneshot::channel();
        let mut state = self.parakeet.state();
        let helper = state.helper.as_mut()?;
        if !helper.messages.same_channel(&self.messages) {
            return None;
        }
        let rest_ms = rest.len() as u64 * 1000 / u64::from(PIPELINE_SAMPLE_RATE);
        helper.waiting.insert(
            self.id,
            Waiting {
                answer: sender,
                time: Duration::from_millis(rest_ms) / SPEED,
            },
        );
        // The helper takes one after the other.
        let time = patience() + helper.waiting.values().map(|w| w.time).sum::<Duration>();
        let sent = self.messages.send(message("finish", self.id, rest));
        drop(state);
        self.finished = true;
        sent.ok()?;
        Some(Heard {
            parakeet: self.parakeet.clone(),
            messages: self.messages.clone(),
            answer,
            audio_s: samples.len() as f64 / f64::from(PIPELINE_SAMPLE_RATE),
            stopped: Instant::now(),
            time,
        })
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.messages.send(message("cancel", self.id, &[]));
        }
    }
}

/// A finished recording whose text is on its way.
pub struct Heard {
    parakeet: Parakeet,
    messages: Sender<Vec<u8>>,
    answer: oneshot::Receiver<Answer>,
    audio_s: f64,
    stopped: Instant,
    time: Duration,
}

impl Heard {
    /// `None`: Whisper has to transcribe the recording.
    pub async fn transcript(self) -> Option<Transcript> {
        let answer = match tokio::time::timeout(self.time, self.answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => {
                eprintln!("[parakeet] no answer; Whisper transcribes");
                return None;
            }
            Err(_) => {
                eprintln!(
                    "[parakeet] no answer in {}ms; Whisper transcribes",
                    self.time.as_millis()
                );
                // It hangs. Its end starts a new one.
                let state = self.parakeet.state();
                let same = |helper: &Helper| helper.messages.same_channel(&self.messages);
                if state.helper.as_ref().is_some_and(same) {
                    state.kill();
                }
                return None;
            }
        };
        let waited = self.stopped.elapsed().as_millis();
        eprintln!(
            "[parakeet] latency_ms={waited} helper_ms={} audio_s={:.2} tokens={} peak_mb={}",
            answer.ms,
            self.audio_s,
            answer.tokens.len(),
            answer.peak_mb,
        );
        if !has_words(&answer.text) {
            eprintln!("[parakeet] no words, although somebody spoke; Whisper transcribes");
            return None;
        }
        Some(answer.into_transcript(waited))
    }
}

impl Answer {
    /// The place for what only Parakeet's text needs, with its token times.
    fn into_transcript(self, latency_ms: u128) -> Transcript {
        Transcript {
            raw_json: serde_json::json!({ "model": "parakeet-tdt-0.6b-v3", "heard": self })
                .to_string(),
            text: finished(self.text),
            latency_ms,
            skipped_audio: false,
            may_lack_words: false,
        }
    }
}

/// Parakeet often forgets the full stop at the very end.
fn finished(mut text: String) -> String {
    if text.ends_with(char::is_alphanumeric) {
        text.push('.');
    }
    text
}

/// The helper next to the running `bolo`, or why there is none.
fn locate() -> Result<PathBuf, &'static str> {
    if !SUPPORTED {
        return Err("Parakeet is only for Macs with Apple silicon");
    }
    std::env::current_exe()
        .and_then(|bolo| bolo.canonicalize())
        .map(|bolo| bolo.with_file_name(HELPER))
        .ok()
        .filter(|helper| helper.is_file())
        .ok_or("Parakeet is not installed yet: run ./install.sh in the Bolo folder, then start Bolo again")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::testing::wait_for;
    use crate::stt::groq::encode_wav_bytes;
    use crate::stt::tests::{transcript, ScriptedStt};
    use crate::stt::{transcribe_dictation, transcribe_speech};
    use std::os::unix::fs::PermissionsExt;

    const READY: &str = r#"echo '{"ready":{"ms":1}}'"#;
    /// Not `exec cat`: with it nobody holds the helper's output, and Bolo takes
    /// it for dead.
    const STAY: &str = "cat > /dev/null; exit";

    /// The line of a helper that heard `text`.
    fn heard(id: u32, text: &str) -> String {
        format!(
            r#"echo '{{"heard":{{"id":{id},"text":"{text}","tokens":[[" Hi",0.32,0.4,0.98]],"ms":1,"peak_mb":9}}}}'"#
        )
    }

    /// Parakeet with a shell script as its helper, and Whisper with answers.
    struct Lab {
        dir: PathBuf,
        stt: ParakeetStt,
        whisper: Arc<ScriptedStt>,
        runtime: tokio::runtime::Runtime,
    }

    impl Lab {
        fn new(name: &str, script: &str, whisper: &[&str]) -> Self {
            let dir =
                std::env::temp_dir().join(format!("bolo-parakeet-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let helper = dir.join(HELPER);
            let script = format!(
                "#!/bin/sh\ncd '{}'\necho $$ > pid; echo x >> starts\n{script}\n",
                dir.display()
            );
            std::fs::write(&helper, script).unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let model = dir.clone();
            let whisper = Arc::new(ScriptedStt::new(
                whisper.iter().map(|text| transcript(text)).collect(),
            ));
            Self {
                stt: ParakeetStt {
                    parakeet: Parakeet::keep(helper, move |_, _| Ok(model.clone())),
                    whisper: Arc::clone(&whisper) as _,
                },
                dir,
                whisper,
                runtime: tokio::runtime::Runtime::new().unwrap(),
            }
        }

        fn ready(self) -> Self {
            wait_for("the helper is ready", || {
                self.stt.parakeet.state().helper.is_some()
            });
            self
        }

        /// Speaks `spoken`, stops, and returns the text. `rest` is the sound
        /// that only the finished recording has.
        fn dictate(&self, spoken: &[i16], rest: &[i16]) -> String {
            let mut recording = self.stt.parakeet.listen();
            if let Some(recording) = &mut recording {
                recording.hear(spoken);
            }
            self.stop(recording, &[spoken, rest].concat())
        }

        fn stop(&self, recording: Option<Recording>, samples: &[i16]) -> String {
            let heard = recording.and_then(|recording| recording.finish(samples));
            let wav = encode_wav_bytes(samples).unwrap();
            self.runtime
                .block_on(transcribe_dictation(&self.stt, heard, &wav))
                .unwrap()
                .unwrap()
                .text
        }

        fn whisper_calls(&self) -> usize {
            self.whisper.calls.lock().unwrap().len()
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("starts")).map_or(0, |s| s.lines().count())
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_helper_hears_the_words_while_they_are_spoken_and_the_rest_at_the_stop() {
        let expected = [
            message("audio", 1, &[7; 512]),
            message("audio", 1, &[8; 512]),
            message("finish", 1, &[9; 100]),
        ]
        .concat();
        let script = format!(
            "{READY}; head -c {} > heard; {}; {STAY}",
            expected.len(),
            heard(1, "Hello there.")
        );
        let lab = Lab::new("words", &script, &[]).ready();
        let mut recording = lab.stt.parakeet.listen().unwrap();
        recording.hear(&[7; 512]);
        recording.hear(&[8; 512]);
        let all = [vec![7; 512], vec![8; 512], vec![9; 100]].concat();
        assert_eq!(lab.stop(Some(recording), &all), "Hello there.");
        assert_eq!(std::fs::read(lab.dir.join("heard")).unwrap(), expected);
        assert_eq!(lab.whisper_calls(), 0);
        assert_eq!(lab.stt.parakeet.note(), "Parakeet is ready.");
    }

    #[test]
    fn until_the_helper_is_ready_whisper_does_the_work() {
        let lab = Lab::new("loading", STAY, &["From Whisper."]);
        assert_eq!(lab.dictate(&[7; 512], &[]), "From Whisper.");
        assert!(lab.stt.parakeet.note().contains("loading"));
    }

    #[test]
    fn a_dictation_that_began_too_early_is_heard_whole() {
        let whole = message("finish", 1, &[7; 700]);
        let script = format!(
            "until [ -e go ]; do sleep 0.02; done; {READY}; head -c {} > heard; {}; {STAY}",
            whole.len(),
            heard(1, "All of it.")
        );
        let lab = Lab::new("early", &script, &[]);
        assert!(lab.stt.parakeet.listen().is_none());
        std::fs::write(lab.dir.join("go"), "").unwrap();
        let lab = lab.ready();
        assert_eq!(lab.stop(None, &[7; 700]), "All of it.");
        assert_eq!(std::fs::read(lab.dir.join("heard")).unwrap(), whole);
    }

    #[test]
    fn whisper_steps_in_when_the_helper_dies_and_the_next_dictation_has_a_new_one() {
        // The first one dies in the middle of the recording.
        let script = format!(
            "{READY}; if [ $(wc -l < starts) -eq 1 ]; then head -c 100 > heard; exit 1; fi; \
             head -c {} > heard; {}; {STAY}",
            [message("audio", 2, &[7; 512]), message("finish", 2, &[])]
                .concat()
                .len(),
            heard(2, "From the new one.")
        );
        let lab = Lab::new("dies", &script, &["From Whisper."]).ready();
        let mut recording = lab.stt.parakeet.listen().unwrap();
        recording.hear(&[7; 512]);
        wait_for("it is noticed", || {
            lab.stt.parakeet.state().helper.is_none()
        });
        assert_eq!(lab.stop(Some(recording), &[7; 512]), "From Whisper.");
        let lab = lab.ready();
        assert_eq!(lab.dictate(&[7; 512], &[]), "From the new one.");
        assert_eq!(lab.whisper_calls(), 1);
    }

    #[test]
    fn whisper_steps_in_when_the_helper_dies_while_it_transcribes() {
        let bytes = message("finish", 1, &[7; 512]).len();
        let script = format!("{READY}; head -c {bytes} > heard; exit 1");
        let lab = Lab::new("dies-late", &script, &["From Whisper."]).ready();
        let start = Instant::now();
        assert_eq!(
            lab.stop(lab.stt.parakeet.listen(), &[7; 512]),
            "From Whisper."
        );
        assert!(
            start.elapsed() < PATIENCE,
            "nobody has to wait for the dead"
        );
    }

    #[test]
    fn whisper_steps_in_when_the_helper_hangs_and_a_new_one_starts() {
        let lab = Lab::new(
            "hangs",
            &format!("{READY}; exec sleep 60"),
            &["From Whisper."],
        )
        .ready();
        let start = Instant::now();
        // More than a pipe holds, so that writing hangs too.
        assert_eq!(lab.dictate(&[7; 100_000], &[]), "From Whisper.");
        let waited = start.elapsed();
        assert!(
            waited >= PATIENCE && waited < PATIENCE * 2,
            "waited {waited:?}"
        );
        wait_for("a new one runs", || lab.starts() == 2);
    }

    #[test]
    fn whisper_steps_in_when_no_words_come_back() {
        let failed = r#"echo '{"failed":{"id":1,"error":"too short"}}'"#.to_string();
        for (name, answer) in [
            ("empty", heard(1, "")),
            ("comma", heard(1, ",")),
            ("failed", failed),
        ] {
            let bytes = message("finish", 1, &[7; 512]).len();
            let script = format!("{READY}; head -c {bytes} > heard; {answer}; {STAY}");
            let lab = Lab::new(name, &script, &["From Whisper."]).ready();
            assert_eq!(
                lab.stop(lab.stt.parakeet.listen(), &[7; 512]),
                "From Whisper.",
                "{name}"
            );
            assert_eq!(lab.starts(), 1, "{name}: the helper itself is well");
        }
    }

    #[test]
    fn a_line_without_sense_is_ignored_and_never_logged_as_words() {
        let bytes = message("finish", 1, &[7; 512]).len();
        let script = format!(
            "{READY}; head -c {bytes} > heard; echo '{{\"heard\":'; {}; {}; {STAY}",
            heard(9, "Somebody else said this."),
            heard(1, "Hello.")
        );
        let lab = Lab::new("sense", &script, &[]).ready();
        assert_eq!(lab.stop(lab.stt.parakeet.listen(), &[7; 512]), "Hello.");
    }

    #[test]
    fn two_dictations_right_after_each_other_keep_their_own_words() {
        // The second starts, and stops, before the first has its text.
        let sent = |id| {
            [message("audio", id, &[7; 512]), message("finish", id, &[])]
                .concat()
                .len()
        };
        let bytes = sent(1) + sent(2);
        let script = format!(
            "{READY}; head -c {bytes} > heard; {}; {}; {STAY}",
            heard(2, "Second."),
            heard(1, "First.")
        );
        let lab = Lab::new("two", &script, &[]).ready();
        let speak = |samples: &[i16]| {
            let mut recording = lab.stt.parakeet.listen().unwrap();
            recording.hear(samples);
            recording.finish(samples).unwrap()
        };
        let (first, second) = (speak(&[7; 512]), speak(&[8; 512]));
        let text = |heard: Heard| lab.runtime.block_on(heard.transcript()).unwrap().text;
        assert_eq!(text(first), "First.");
        assert_eq!(text(second), "Second.");
    }

    #[test]
    fn turned_off_whisper_does_the_work_at_once_and_no_helper_comes_back() {
        let script = format!("{READY}; {STAY}");
        let lab = Lab::new("off", &script, &["From Whisper.", "Again."]).ready();
        let mut recording = lab.stt.parakeet.listen().unwrap();
        recording.hear(&[7; 512]);
        lab.stt.parakeet.turn_off();
        let start = Instant::now();
        assert_eq!(lab.stop(Some(recording), &[7; 512]), "From Whisper.");
        assert_eq!(lab.dictate(&[7; 512], &[]), "Again.");
        assert!(start.elapsed() < PATIENCE);
        let pid = std::fs::read_to_string(lab.dir.join("pid")).unwrap();
        wait_for("the helper is gone", || {
            let alive = Command::new("kill").args(["-0", pid.trim()]).status();
            !alive.unwrap().success()
        });
        // A new one would come after a second.
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(lab.starts(), 1);
        assert!(lab.stt.parakeet.note().starts_with("Whisper does the work"));
    }

    #[test]
    fn a_dropped_recording_is_cancelled() {
        let expected = [message("audio", 1, &[7; 512]), message("cancel", 1, &[])].concat();
        let script = format!(
            "{READY}; head -c {} > heard; touch done; {STAY}",
            expected.len()
        );
        let lab = Lab::new("cancel", &script, &[]).ready();
        let mut recording = lab.stt.parakeet.listen().unwrap();
        recording.hear(&[7; 512]);
        drop(recording);
        wait_for("it was told", || lab.dir.join("done").exists());
        assert_eq!(std::fs::read(lab.dir.join("heard")).unwrap(), expected);
    }

    #[test]
    fn a_recording_from_a_file_goes_to_the_helper_and_has_more_time() {
        let samples = vec![7; 16_000 * 10];
        let bytes = message("finish", 1, &samples).len();
        // Later than a dictation may be: 10 s of sound add 200 ms.
        let script = format!(
            "{READY}; head -c {bytes} > heard; sleep 2.05; {}; {STAY}",
            heard(1, "From a file.")
        );
        let lab = Lab::new("file", &script, &[]).ready();
        let wav = encode_wav_bytes(&samples).unwrap();
        let text = lab
            .runtime
            .block_on(transcribe_speech(&lab.stt, &wav))
            .unwrap()
            .unwrap()
            .text;
        assert_eq!(text, "From a file.");
    }

    #[test]
    fn the_transcript_keeps_the_token_times() {
        let line = r#"{"heard":{"id":1,"text":"Hi","tokens":[[" Hi",0.32,0.4,0.98]],"ms":48,"peak_mb":71}}"#;
        let Ok(Line::Heard(answer)) = serde_json::from_str(line) else {
            panic!("not understood");
        };
        let raw = answer.into_transcript(50).raw_json;
        assert!(raw.contains(r#"[" Hi",0.32,0.4,0.98]"#), "{raw}");
    }

    #[test]
    fn a_text_ends_with_a_mark() {
        for (heard, written) in [
            ("I saw it", "I saw it."),
            ("Call 42", "Call 42."),
            ("Did you?", "Did you?"),
            ("He said \"go.\"", "He said \"go.\""),
            ("", ""),
        ] {
            assert_eq!(finished(heard.to_string()), written);
        }
    }

    #[test]
    fn without_a_helper_whisper_does_the_work_and_the_page_says_why() {
        let why = locate().unwrap_err(); // there is none beside the test program
        assert_eq!(why.contains("only for Macs"), !SUPPORTED);
        let parakeet = Parakeet::start();
        assert!(parakeet.is_far_from_ready());
        assert_eq!(parakeet.note(), format!("{why}. Whisper does the work."));
        parakeet.wait_until_loaded(); // at once
        assert!(parakeet.listen().is_none());
    }
}
