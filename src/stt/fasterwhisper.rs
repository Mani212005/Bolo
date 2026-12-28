use crate::stt::{SttProvider, Transcript};
use anyhow::{anyhow, Context};
use base64::Engine;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Local CTranslate2/INT8 backend via a persistent `faster-whisper` Python
/// sidecar (see fw_server.py). Audio never leaves the machine; the sidecar
/// loads the model once and answers JSON-line requests. After sitting idle it
/// is stopped to free its memory, and started again by the next dictation.
pub struct FasterWhisperStt {
    inner: Arc<Inner>,
}

/// Builds the command that starts one sidecar process.
type Launcher = Box<dyn Fn() -> anyhow::Result<Command> + Send + Sync>;

struct Inner {
    sidecar: Mutex<Option<Sidecar>>,
    /// When the sidecar last started or answered, or a dictation began.
    last_used: Mutex<Instant>,
    model: String,
    launcher: Launcher,
    deadlines: Deadlines,
}

/// How long the daemon waits on the sidecar before it calls it stalled.
#[derive(Clone, Copy, Debug)]
struct Deadlines {
    /// A reply may take this long plus `per_audio_second` for every second of
    /// audio, counted from when the request was sent or the model finished
    /// loading, whichever is later.
    reply_base: Duration,
    per_audio_second: f64,
    /// Loading a cached model, from the sidecar's start to its "ready" line.
    /// A first-time model download (the sidecar says "downloading") has no
    /// deadline: it takes as long as the network needs.
    load: Duration,
}

impl Deadlines {
    /// 30 s plus twice the audio length. Healthy CPU transcription runs well
    /// under real time (a 10 s dictation takes 1-3 s with the small INT8
    /// models), so a reply that takes longer than twice the audio plus half a
    /// minute is a stall, not a slow decode; a dictation of 10 s gives up
    /// after 50 s instead of never. Model loading is not counted against it.
    const DEFAULT: Self = Self {
        reply_base: Duration::from_secs(30),
        per_audio_second: 2.0,
        load: Duration::from_secs(600),
    };

    fn reply(&self, audio_s: f64) -> Duration {
        self.reply_base + Duration::from_secs_f64(self.per_audio_second * audio_s.max(0.0))
    }
}

struct Sidecar {
    child: Child,
    /// Requests for the sidecar's stdin, written on their own thread: one holds
    /// a whole recording, and a sidecar that is busy or stuck does not read it.
    requests: Sender<String>,
    /// Reply lines from the sidecar's stdout, read on their own thread so a
    /// request can give up on a sidecar that never answers.
    replies: Receiver<std::io::Result<String>>,
    started: Instant,
    /// When the sidecar printed "ready" (the model is loaded).
    ready: Arc<OnceLock<Instant>>,
    /// The sidecar printed "downloading": the model is not cached yet.
    downloading: Arc<AtomicBool>,
}

impl Sidecar {
    fn spawn(launcher: &Launcher) -> anyhow::Result<Self> {
        let mut child = launcher()?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to start faster-whisper sidecar")?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (requests, rx) = crossbeam_channel::unbounded::<String>();
        std::thread::Builder::new()
            .name("bolo-fw-stdin".into())
            .spawn(move || {
                for request in rx {
                    if writeln!(stdin, "{request}").is_err() {
                        break;
                    }
                }
            })
            .context("failed to start the sidecar writer")?;
        let (tx, replies) = crossbeam_channel::unbounded();
        std::thread::Builder::new()
            .name("bolo-fw-stdout".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .context("failed to start the sidecar reader")?;
        let ready = Arc::new(OnceLock::new());
        let ready_writer = Arc::clone(&ready);
        let downloading = Arc::new(AtomicBool::new(false));
        let downloading_writer = Arc::clone(&downloading);
        std::thread::Builder::new()
            .name("bolo-fw-stderr".into())
            .spawn(move || {
                // The sidecar's own log, passed through to the daemon log.
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    match line.trim() {
                        "ready" => {
                            let _ = ready_writer.set(Instant::now());
                        }
                        "downloading" => downloading_writer.store(true, Ordering::Release),
                        _ => {}
                    }
                    eprintln!("{line}");
                }
            })
            .context("failed to start the sidecar log reader")?;
        eprintln!("[fw] sidecar started pid={}", child.id());
        Ok(Self {
            child,
            requests,
            replies,
            started: Instant::now(),
            ready,
            downloading,
        })
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Sends one request and waits for its reply line, at most `deadlines`
    /// allow. `Err` means the sidecar is unusable: it died or stalled.
    fn exchange(
        &mut self,
        req: &serde_json::Value,
        audio_s: f64,
        deadlines: &Deadlines,
    ) -> Result<String, SidecarFault> {
        self.requests
            .send(req.to_string())
            .map_err(|_| SidecarFault::Died)?;
        let sent = Instant::now();
        let reply_deadline = deadlines.reply(audio_s);
        loop {
            match self.replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(line)) => return Ok(line),
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Err(SidecarFault::Died),
                Err(RecvTimeoutError::Timeout) => {}
            }
            match self.ready.get() {
                Some(&ready) => {
                    let waited = Instant::now() - sent.max(ready);
                    if waited >= reply_deadline {
                        return Err(SidecarFault::Stalled(waited));
                    }
                }
                None if self.downloading.load(Ordering::Acquire) => {}
                None => {
                    let loading = self.started.elapsed();
                    if loading >= deadlines.load {
                        return Err(SidecarFault::Stalled(loading));
                    }
                }
            }
        }
    }
}

enum SidecarFault {
    Died,
    Stalled(Duration),
}

/// One-time venv setup: python3 -m venv + pip install faster-whisper.
fn ensure_venv() -> anyhow::Result<PathBuf> {
    let venv = crate::userdata::data_dir().join("fw-venv");
    let python = venv.join("bin/python");
    if !python.exists() {
        eprintln!("[fw] creating venv + installing faster-whisper (one-time, a few minutes)…");
        let status = Command::new("python3")
            .args(["-m", "venv"])
            .arg(&venv)
            .status()
            .context("python3 not found (needed for the faster-whisper backend)")?;
        anyhow::ensure!(status.success(), "python3 -m venv failed");
        let status = Command::new(venv.join("bin/pip"))
            .args(["install", "--quiet", "faster-whisper"])
            .status()?;
        anyhow::ensure!(status.success(), "pip install faster-whisper failed");
        eprintln!("[fw] venv ready");
    }
    Ok(python)
}

/// Puts the script in place, if it is not there already: writing it again would
/// leave an empty one on a full disk, and no engine.
fn place_script(path: &Path, script: &str) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|there| there == script.as_bytes()) {
        return Ok(());
    }
    std::fs::write(path, script)
}

/// The real sidecar: fw_server.py in the private venv.
fn venv_launcher(model: String, threads: usize) -> Launcher {
    Box::new(move || {
        let python = ensure_venv()?;
        let script = crate::userdata::data_dir().join("fw_server.py");
        place_script(&script, include_str!("fw_server.py"))
            .with_context(|| format!("cannot write {}", script.display()))?;
        eprintln!("[fw] starting sidecar model={model} threads={threads}");
        let mut command = Command::new(python);
        command
            .arg(&script)
            .arg(&model)
            .arg(threads.to_string())
            // Keep faster-whisper's own model downloads out of snap-polluted
            // default cache locations.
            .env("HF_HOME", crate::userdata::data_dir().join("hf-cache"));
        Ok(command)
    })
}

impl FasterWhisperStt {
    pub fn new(model: &str) -> anyhow::Result<Self> {
        ensure_venv()?; // fail fast at startup, before any recording
                        // macOS Apple Silicon performs best with 4 compute threads, to avoid
                        // thread contention across the E and P cores.
        let threads = std::cmp::min(
            4,
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
        );
        Self::with_launcher(
            model,
            venv_launcher(model.to_string(), threads),
            Deadlines::DEFAULT,
        )
    }

    fn with_launcher(
        model: &str,
        launcher: Launcher,
        deadlines: Deadlines,
    ) -> anyhow::Result<Self> {
        // Warm up now: the sidecar downloads (first time) and loads the
        // model at spawn, so the first dictation doesn't pay for it.
        let sidecar = Sidecar::spawn(&launcher)?;
        Ok(Self {
            inner: Arc::new(Inner {
                sidecar: Mutex::new(Some(sidecar)),
                last_used: Mutex::new(Instant::now()),
                model: model.to_string(),
                launcher,
                deadlines,
            }),
        })
    }
}

impl Inner {
    fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// Starts the sidecar if it is not running; it loads the model on its own.
    fn ensure_started(&self, guard: &mut Option<Sidecar>) -> anyhow::Result<()> {
        if guard.is_none() {
            *guard = Some(Sidecar::spawn(&self.launcher)?);
        }
        Ok(())
    }

    fn warm(&self) {
        let mut guard = self.sidecar.lock().unwrap_or_else(|e| e.into_inner());
        self.touch();
        if let Err(e) = self.ensure_started(&mut guard) {
            eprintln!("[fw] sidecar start failed: {e:#}");
        }
    }

    /// Stops the sidecar if it went unused for `idle` since it became ready,
    /// waiting for a running request first. A sidecar still downloading or
    /// loading its model is left alone. Says whether it stopped one.
    fn stop_if_idle(&self, idle: Duration) -> bool {
        let mut guard = self.sidecar.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ready) = guard.as_ref().and_then(|sc| sc.ready.get().copied()) else {
            return false;
        };
        let unused = self
            .last_used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
            .min(ready.elapsed());
        if unused < idle {
            return false;
        }
        let mut sidecar = guard.take().expect("sidecar checked above");
        sidecar.stop();
        eprintln!(
            "[fw] sidecar stopped after {}s unused; the next dictation starts it again",
            unused.as_secs()
        );
        true
    }

    fn request(&self, wav: &str, audio_s: f64) -> anyhow::Result<(String, u128)> {
        let mut guard = self.sidecar.lock().unwrap_or_else(|e| e.into_inner());
        self.touch();
        self.ensure_started(&mut guard)?;
        let sc = guard.as_mut().expect("sidecar just ensured");
        let req = serde_json::json!({
            "wav": wav,
            "initial_prompt": crate::userdata::vocabulary_prompt(),
        });
        let reply = match sc.exchange(&req, audio_s, &self.deadlines) {
            Ok(reply) => reply,
            Err(fault) => {
                sc.stop();
                let error = match fault {
                    SidecarFault::Died => anyhow!("faster-whisper sidecar died; restarted it"),
                    SidecarFault::Stalled(waited) => {
                        eprintln!(
                            "[fw] sidecar stalled: no reply after {}s (deadline {}s for {:.1}s of audio); restarting",
                            waited.as_secs(),
                            self.deadlines.reply(audio_s).as_secs(),
                            audio_s
                        );
                        anyhow!(
                            "faster-whisper did not answer in {}s; restarted it",
                            waited.as_secs()
                        )
                    }
                };
                // Restart now so the next dictation finds a loading or ready
                // engine; if even that fails, the next request tries again.
                *guard = match Sidecar::spawn(&self.launcher) {
                    Ok(fresh) => Some(fresh),
                    Err(e) => {
                        eprintln!("[fw] sidecar restart failed: {e:#}");
                        None
                    }
                };
                return Err(error);
            }
        };
        self.touch();
        let json: serde_json::Value =
            serde_json::from_str(&reply).context("sidecar returned non-JSON")?;
        if let Some(err) = json.get("error").and_then(|e| e.as_str()) {
            return Err(anyhow!("faster-whisper: {err}"));
        }
        let text = json["text"].as_str().unwrap_or_default().trim().to_string();
        let latency = json["latency_ms"].as_u64().unwrap_or(0) as u128;
        Ok((text, latency))
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(sc) = self
            .sidecar
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            sc.stop();
        }
    }
}

#[async_trait::async_trait]
impl SttProvider for FasterWhisperStt {
    async fn transcribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        let audio_s = (wav_bytes.len().saturating_sub(44)) as f64
            / (2.0 * crate::config::PIPELINE_SAMPLE_RATE as f64);
        // Through the pipe, not a file: a full disk must not cost the words.
        let wav = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
        let inner = Arc::clone(&self.inner);
        let t0 = Instant::now();
        // Blocking pipe I/O behind the Mutex - off the async runtime.
        let (text, sidecar_ms) = tokio::task::spawn_blocking(move || inner.request(&wav, audio_s))
            .await
            .context("faster-whisper task panicked")??;
        let latency_ms = t0.elapsed().as_millis();
        let raw_json = serde_json::json!({
            "model": self.inner.model, "engine": "faster-whisper", "text": text,
            "sidecar_ms": sidecar_ms as u64,
        })
        .to_string();
        eprintln!(
            "[fw]      model={} latency_ms={} (sidecar_ms={}) audio_s={:.2} rtf={:.2}",
            self.inner.model,
            latency_ms,
            sidecar_ms,
            audio_s,
            latency_ms as f64 / 1000.0 / audio_s.max(0.001)
        );
        Ok(Transcript {
            text,
            raw_json,
            latency_ms,
            skipped_audio: false,
            may_lack_words: false,
        })
    }

    fn warmup(&self) {
        self.inner.warm();
    }

    fn unload_if_idle(&self, idle: Duration) {
        self.inner.stop_if_idle(idle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in sidecar: a shell script with a private state directory,
    /// counting its starts there.
    struct FakeSidecar {
        dir: PathBuf,
    }

    impl FakeSidecar {
        /// `script` runs with `$n` = which start this is (1, 2, ...).
        fn new(tag: &str, script: &str) -> (Self, Launcher) {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "bolo-fake-sidecar-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            // `starts` last and in one step: a test must never read it half written.
            let body = format!(
                "n=$(( $(cat starts 2>/dev/null || echo 0) + 1 ))\necho $$ >> pids\necho $n > new && mv new starts\n{script}"
            );
            let cwd = dir.clone();
            let launcher: Launcher = Box::new(move || {
                let mut command = Command::new("/bin/sh");
                command.arg("-c").arg(&body).current_dir(&cwd);
                Ok(command)
            });
            (Self { dir }, launcher)
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("starts"))
                .map(|s| s.trim().parse().unwrap())
                .unwrap_or(0)
        }

        fn pid(&self, start: usize) -> String {
            std::fs::read_to_string(self.dir.join("pids"))
                .unwrap()
                .lines()
                .nth(start - 1)
                .unwrap()
                .to_string()
        }
    }

    impl Drop for FakeSidecar {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Waits for the sidecar's `start`th process to be running.
    fn wait_for_start(fake: &FakeSidecar, start: usize) {
        let until = Instant::now() + Duration::from_secs(10);
        while fake.starts() < start && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(fake.starts() >= start, "sidecar start {start} never ran");
    }

    /// Waits for the running sidecar to print "ready".
    fn wait_for_ready(stt: &FasterWhisperStt) {
        let until = Instant::now() + Duration::from_secs(10);
        let ready = || {
            stt.inner
                .sidecar
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|sc| sc.ready.get().is_some())
        };
        while !ready() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready(), "sidecar never became ready");
    }

    const REPLY: &str = r#"echo '{"text":"hello again","latency_ms":1}'"#;

    fn quick(reply_base_ms: u64, load_ms: u64) -> Deadlines {
        Deadlines {
            reply_base: Duration::from_millis(reply_base_ms),
            per_audio_second: 0.0,
            load: Duration::from_millis(load_ms),
        }
    }

    #[test]
    fn a_stalled_sidecar_times_out_and_is_restarted() {
        // The first process loads, takes the request and never answers (a
        // wedged decoder); the restarted one answers.
        let (fake, launcher) = FakeSidecar::new(
            "stall",
            &format!(
                "echo ready >&2\nwhile read line; do\n  [ \"$n\" = 1 ] && exec sleep 600\n  {REPLY}\ndone"
            ),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(500, 10_000)).unwrap();
        wait_for_start(&fake, 1);
        let stalled = fake.pid(1);

        let t0 = Instant::now();
        let err = stt.inner.request("/nonexistent.wav", 1.0).unwrap_err();
        let waited = t0.elapsed();
        assert!(
            err.to_string().contains("did not answer"),
            "unexpected error: {err:#}"
        );
        assert!(
            waited >= Duration::from_millis(500) && waited < Duration::from_secs(5),
            "gave up after {waited:?}"
        );
        assert!(!alive(&stalled), "the stalled sidecar must be killed");
        // A fresh sidecar starts right away, before any further request.
        wait_for_start(&fake, 2);

        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert_eq!(fake.starts(), 2);
    }

    #[test]
    fn model_loading_does_not_count_against_the_reply_deadline() {
        // Loading takes longer than a reply may (a first-time model download).
        let (fake, launcher) = FakeSidecar::new(
            "load",
            &format!("sleep 1.5\necho ready >&2\nwhile read line; do {REPLY}; done"),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(500, 10_000)).unwrap();
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert_eq!(fake.starts(), 1);
    }

    #[test]
    fn a_stalled_cached_load_times_out_at_the_load_deadline_and_restarts() {
        // The model is cached (no "downloading"), but loading it hangs
        // without a word.
        let (fake, launcher) = FakeSidecar::new(
            "never-ready",
            &format!("[ \"$n\" = 1 ] && exec sleep 600\necho ready >&2\nwhile read line; do {REPLY}; done"),
        );
        let t0 = Instant::now();
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(100, 1_000)).unwrap();
        wait_for_start(&fake, 1);
        let err = stt.inner.request("/nonexistent.wav", 1.0).unwrap_err();
        assert!(
            err.to_string().contains("did not answer"),
            "unexpected error: {err:#}"
        );
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(1_000) && waited < Duration::from_secs(5),
            "gave up after {waited:?}"
        );
        assert!(!alive(&fake.pid(1)));
        wait_for_start(&fake, 2);
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
    }

    #[test]
    fn a_slow_first_model_download_outlasts_the_load_deadline() {
        // The model is not cached: the download runs well past the load
        // deadline, printing progress now and then, and then loads.
        let (fake, launcher) = FakeSidecar::new(
            "download",
            &format!(
                "echo downloading >&2\nfor i in 1 2 3 4 5; do sleep 0.5; echo \"fetched $i/5\" >&2; done\necho ready >&2\nwhile read line; do {REPLY}; done"
            ),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(500, 1_000)).unwrap();
        let t0 = Instant::now();
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert!(t0.elapsed() >= Duration::from_millis(2_000));
        assert_eq!(fake.starts(), 1);
    }

    #[test]
    fn a_sidecar_that_dies_is_restarted() {
        let (fake, launcher) = FakeSidecar::new(
            "dies",
            &format!(
                "echo ready >&2\nwhile read line; do\n  [ \"$n\" = 1 ] && exit 1\n  {REPLY}\ndone"
            ),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(5_000, 10_000)).unwrap();
        let err = stt.inner.request("/nonexistent.wav", 1.0).unwrap_err();
        assert!(
            err.to_string().contains("died"),
            "unexpected error: {err:#}"
        );
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert_eq!(fake.starts(), 2);
    }

    #[test]
    fn an_idle_sidecar_is_stopped_and_the_next_dictation_starts_it_again() {
        let (fake, launcher) = FakeSidecar::new(
            "idle",
            &format!("echo ready >&2\nwhile read line; do {REPLY}; done"),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(5_000, 10_000)).unwrap();
        wait_for_start(&fake, 1);
        wait_for_ready(&stt);
        let first = fake.pid(1);

        assert!(!stt.inner.stop_if_idle(Duration::from_secs(3600)));
        assert!(alive(&first), "a recently used sidecar keeps running");

        assert!(stt.inner.stop_if_idle(Duration::ZERO));
        assert!(!alive(&first), "the idle sidecar is stopped");
        assert!(
            !stt.inner.stop_if_idle(Duration::ZERO),
            "nothing left to stop"
        );

        // The press of the next dictation starts it, before any request.
        stt.warmup();
        wait_for_start(&fake, 2);
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert_eq!(fake.starts(), 2);
    }

    #[test]
    fn a_request_after_an_idle_stop_starts_the_sidecar_itself() {
        let (fake, launcher) = FakeSidecar::new(
            "idle-request",
            &format!("sleep 0.3\necho ready >&2\nwhile read line; do {REPLY}; done"),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(5_000, 10_000)).unwrap();
        wait_for_start(&fake, 1);
        wait_for_ready(&stt);
        assert!(stt.inner.stop_if_idle(Duration::ZERO));
        // A dashboard upload or recovery, with no dictation to warm it up.
        let (text, _) = stt.inner.request("/nonexistent.wav", 1.0).unwrap();
        assert_eq!(text, "hello again");
        assert_eq!(fake.starts(), 2);
    }

    #[test]
    fn a_sidecar_still_downloading_its_model_is_not_stopped_as_idle() {
        let (fake, launcher) = FakeSidecar::new(
            "idle-download",
            &format!(
                "echo downloading >&2\nwhile [ ! -e go ]; do sleep 0.05; done\necho ready >&2\nwhile read line; do {REPLY}; done"
            ),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(5_000, 1_000)).unwrap();
        wait_for_start(&fake, 1);
        std::thread::sleep(Duration::from_millis(700));

        assert!(
            !stt.inner.stop_if_idle(Duration::from_millis(500)),
            "a downloading sidecar must not be stopped"
        );
        assert!(alive(&fake.pid(1)), "the download keeps running");

        std::fs::write(fake.dir.join("go"), "").unwrap();
        wait_for_ready(&stt);
        assert!(
            !stt.inner.stop_if_idle(Duration::from_millis(500)),
            "idle time counts from ready, not from spawn"
        );
        std::thread::sleep(Duration::from_millis(600));
        assert!(stt.inner.stop_if_idle(Duration::from_millis(500)));
        assert!(!alive(&fake.pid(1)));
        assert_eq!(fake.starts(), 1);
    }

    #[test]
    fn the_reply_deadline_grows_with_the_audio() {
        let d = Deadlines::DEFAULT;
        assert_eq!(d.reply(0.0), Duration::from_secs(30));
        assert_eq!(d.reply(10.0), Duration::from_secs(50));
        assert_eq!(d.reply(1800.0), Duration::from_secs(3630));
    }

    #[test]
    fn a_stuck_sidecar_that_never_reads_a_long_recording_times_out() {
        let (fake, launcher) = FakeSidecar::new(
            "never-reads",
            &format!("echo ready >&2\n[ \"$n\" = 1 ] && exec sleep 600\nwhile read line; do {REPLY}; done"),
        );
        let stt = FasterWhisperStt::with_launcher("fake", launcher, quick(500, 10_000)).unwrap();
        wait_for_start(&fake, 1);
        // Far more than a pipe holds.
        let t0 = Instant::now();
        let err = stt.inner.request(&"A".repeat(4_000_000), 1.0).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err:#}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        let (text, _) = stt.inner.request("AAAA", 1.0).unwrap();
        assert_eq!(text, "hello again");
    }

    #[test]
    fn the_engine_script_is_left_alone_when_it_is_already_there() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("bolo-fw-script-{}.py", std::process::id()));
        place_script(&path, "old").unwrap();
        place_script(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        // Stands in for a full disk: the file cannot be written any more.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        place_script(&path, "new").unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}
