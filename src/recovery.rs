//! Never lose words. Until a dictation's words are in the history, its speech
//! and text live on disk under `~/.local/share/bolo/recovery` (mode 0700,
//! files 0600):
//!
//! * `<audio_id>.pcm`: the speech of a segment, checkpointed while it is being
//!   recorded (raw 16 kHz mono s16le, the WAV's data). Removed once the
//!   segment's WAV is saved in the recordings folder.
//! * `<draft_id>.json`: a session's [`Draft`]: its pieces in order, each spoken
//!   piece's transcript once known, and the finished text before it is pasted.
//!   Removed once the dictation is in the history.
//!
//! A live session owns its files; [`recover_pending`] turns everything else (a
//! crash, a failed paste, a stalled speech engine) into history rows.

use crate::config::PIPELINE_SAMPLE_RATE;
use crate::stt::SttProvider;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub fn dir() -> PathBuf {
    crate::userdata::data_dir().join("recovery")
}

/// Creates the recovery directory, private to the user.
fn private_dir() -> io::Result<PathBuf> {
    let dir = dir();
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }
    Ok(dir)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A fresh `rec_<ms>` id, unique within this process even for segments cut in
/// the same millisecond.
pub fn new_audio_id() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let mut ms = now_ms();
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        ms = ms.max(last + 1);
        match LAST.compare_exchange(last, ms, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return format!("rec_{ms}"),
            Err(seen) => last = seen,
        }
    }
}

/// Recovery files a live session of this process is still writing.
static OWNED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

fn own(path: PathBuf) {
    OWNED.lock().unwrap_or_else(|e| e.into_inner()).insert(path);
}

fn disown(path: &Path) {
    OWNED.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
}

fn is_owned(path: &Path) -> bool {
    OWNED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(path)
}

fn checkpoint_path(audio_id: &str) -> PathBuf {
    dir().join(format!("{audio_id}.pcm"))
}

fn open_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// How long a checkpoint waits before it tries a failed write again: from
/// the first wait, doubling up to the last. A full disk then costs a few
/// tries a second at most, and speech goes on disk soon after space is back.
const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_LAST: Duration = Duration::from_secs(4);

/// Opens a checkpoint's file for appending.
type Opener = Box<dyn FnMut(&Path) -> io::Result<Box<dyn Write + Send>> + Send>;

fn open_checkpoint(path: &Path) -> io::Result<Box<dyn Write + Send>> {
    private_dir()?;
    Ok(Box::new(open_private(path)?))
}

/// The speech of the segment being recorded, appended to disk as it is heard
/// so a crash mid-dictation leaves it behind. Speech a write could not take
/// (a full disk) waits in memory, in order, and is tried again after a pause,
/// so the checkpoint catches up once there is space again.
pub struct Checkpoint {
    audio_id: String,
    path: PathBuf,
    open: Opener,
    file: Option<Box<dyn Write + Send>>,
    /// Speech not on disk yet, oldest first.
    waiting: Vec<u8>,
    /// While writes fail: when to try again, and the wait after that.
    retry_at: Option<Instant>,
    backoff: Duration,
    handed_over: bool,
}

impl Checkpoint {
    pub fn new(audio_id: String) -> Self {
        Self::with_opener(audio_id, Box::new(open_checkpoint))
    }

    fn with_opener(audio_id: String, open: Opener) -> Self {
        let path = checkpoint_path(&audio_id);
        own(path.clone());
        Self {
            audio_id,
            path,
            open,
            file: None,
            waiting: Vec::new(),
            retry_at: None,
            backoff: RETRY_FIRST,
            handed_over: false,
        }
    }

    /// Appends speech samples; the file is created with the first ones.
    pub fn append(&mut self, samples: &[i16]) {
        self.append_at(samples, Instant::now());
    }

    fn append_at(&mut self, samples: &[i16], now: Instant) {
        if samples.is_empty() {
            return;
        }
        self.waiting
            .extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        if self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        match self.write_waiting() {
            Ok(()) => {
                if self.retry_at.take().is_some() {
                    eprintln!("[recovery] checkpoint resumed audio_id={}", self.audio_id);
                }
                self.backoff = RETRY_FIRST;
            }
            Err(e) => {
                if self.retry_at.is_none() {
                    eprintln!(
                        "[recovery] checkpoint failed audio_id={}: {e} (trying again)",
                        self.audio_id
                    );
                }
                self.retry_at = Some(now + self.backoff);
                self.backoff = (self.backoff * 2).min(RETRY_LAST);
            }
        }
    }

    /// Writes what is waiting. A write cut short keeps the rest waiting.
    fn write_waiting(&mut self) -> io::Result<()> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert((self.open)(&self.path)?),
        };
        while !self.waiting.is_empty() {
            match file.write(&self.waiting) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.waiting.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// One last try for speech still waiting, before the file changes hands.
    fn write_rest(&mut self) {
        if let Err(e) = self.write_waiting() {
            eprintln!(
                "[recovery] checkpoint incomplete audio_id={}: {} bytes not written: {e}",
                self.audio_id,
                self.waiting.len()
            );
        }
    }

    /// The segment reached the pipeline, whose session now owns the file.
    pub fn hand_over(mut self) -> String {
        self.write_rest();
        self.handed_over = true;
        std::mem::take(&mut self.audio_id)
    }
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        // The segment never reached the pipeline (the endpointer failed):
        // whatever was written is left for recovery.
        if !self.handed_over {
            self.write_rest();
            disown(&self.path);
        }
    }
}

/// The segment's WAV is saved: its checkpoint is no longer needed.
pub fn discard_checkpoint(audio_id: &str) {
    let path = checkpoint_path(audio_id);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("[recovery] cannot remove checkpoint audio_id={audio_id}: {e}"),
    }
    disown(&path);
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DraftPiece {
    Spoken {
        audio_id: String,
        duration_s: f64,
        /// The transcript, once known. `Some("")`: no words were heard.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Inserted {
        text: String,
    },
}

/// What a session has produced so far, written down before anything is pasted.
#[derive(Debug, Serialize, Deserialize)]
pub struct Draft {
    pub id: String,
    pub pieces: Vec<DraftPiece>,
    /// The finished text, once formatted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The history row this draft becomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
}

impl Draft {
    /// A new session's draft, owned by this process until it completes or
    /// is released.
    pub fn start() -> Self {
        let draft = Self {
            id: format!("draft_{}", new_audio_id().trim_start_matches("rec_")),
            pieces: Vec::new(),
            text: None,
            history_id: None,
        };
        own(draft.path());
        draft
    }

    fn path(&self) -> PathBuf {
        dir().join(format!("{}.json", self.id))
    }

    pub fn push_spoken(&mut self, audio_id: &str, duration_s: f64) -> io::Result<()> {
        self.pieces.push(DraftPiece::Spoken {
            audio_id: audio_id.to_string(),
            duration_s,
            text: None,
        });
        self.save()
    }

    pub fn push_inserted(&mut self, text: &str) -> io::Result<()> {
        self.pieces.push(DraftPiece::Inserted {
            text: text.to_string(),
        });
        self.save()
    }

    /// Records a spoken piece's transcript (saved with the next [`Self::save`]).
    pub fn set_transcript(&mut self, audio_id: &str, transcript: &str) {
        for piece in &mut self.pieces {
            if let DraftPiece::Spoken {
                audio_id: id, text, ..
            } = piece
            {
                if id == audio_id {
                    *text = Some(transcript.to_string());
                }
            }
        }
    }

    /// Records the finished text and the history row it becomes, and saves.
    pub fn finish(&mut self, text: &str, history_id: &str) -> io::Result<()> {
        self.text = Some(text.to_string());
        self.history_id = Some(history_id.to_string());
        self.save()
    }

    /// Writes the draft atomically: a crash leaves the old or the new one.
    pub fn save(&self) -> io::Result<()> {
        let dir = private_dir()?;
        let path = self.path();
        let tmp = dir.join(format!("{}.json.tmp", self.id));
        let body = serde_json::to_vec(self)?;
        let saved = (|| {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&body)?;
            file.sync_all()?;
            fs::rename(&tmp, &path)
        })();
        if saved.is_err() {
            // Cut short by a full disk: the space goes back.
            let _ = fs::remove_file(&tmp);
        }
        saved
    }

    fn audio_ids(&self) -> impl Iterator<Item = &str> {
        self.pieces.iter().filter_map(|piece| match piece {
            DraftPiece::Spoken { audio_id, .. } => Some(audio_id.as_str()),
            DraftPiece::Inserted { .. } => None,
        })
    }

    fn release_files(&self) {
        disown(&self.path());
        for audio_id in self.audio_ids() {
            disown(&checkpoint_path(audio_id));
        }
    }

    /// The dictation is in the history (or there was nothing to keep). Speech
    /// whose WAV failed to save is still only checkpointed: then the draft is
    /// released instead, so [`recover_pending`] restores the recordings
    /// without adding the words again, and this returns false.
    pub fn complete(self) -> bool {
        if self
            .audio_ids()
            .any(|audio_id| checkpoint_path(audio_id).exists())
        {
            self.release();
            return false;
        }
        match fs::remove_file(self.path()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("[recovery] cannot remove draft {}: {e}", self.id),
        }
        self.release_files();
        true
    }

    /// The session failed: save what is known and leave its files for
    /// [`recover_pending`].
    pub fn release(self) {
        match self.save() {
            Ok(()) => eprintln!("[recovery] draft {} kept for recovery", self.id),
            Err(e) => eprintln!("[recovery] draft {} could not be kept: {e}", self.id),
        }
        self.release_files();
    }
}

/// What a recovery pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    /// Dictations added to the history.
    pub dictations: usize,
    /// Drafts or checkpoints still waiting (their speech could not be
    /// transcribed yet).
    pub pending: usize,
}

/// Raw checkpoint bytes as a WAV.
fn pcm_to_wav(pcm: &[u8]) -> anyhow::Result<(Vec<u8>, f64)> {
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let duration_s = samples.len() as f64 / PIPELINE_SAMPLE_RATE as f64;
    Ok((crate::stt::groq::encode_wav_bytes(&samples)?, duration_s))
}

/// Saves a segment's recording from its checkpoint, when one is left: its WAV
/// was never saved, or only partly.
fn restore_recording(audio_id: &str) -> anyhow::Result<()> {
    match fs::read(checkpoint_path(audio_id)) {
        // The disk was full all along: there is no speech to restore.
        Ok(pcm) if pcm.len() < 2 => Ok(()),
        Ok(pcm) => {
            let (wav, _) = pcm_to_wav(&pcm)?;
            crate::userdata::save_recording_wav(audio_id, &wav)?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Transcribes a recovered segment. `Ok(None)`: no words.
async fn transcribe(stt: &dyn SttProvider, wav: Vec<u8>) -> anyhow::Result<Option<String>> {
    Ok(crate::stt::transcribe_speech(stt, wav)
        .await?
        .map(|t| t.text.trim().to_string()))
}

fn save_recovered(id: &str, text: &str, audio_id: Option<&str>, duration_s: f64) -> io::Result<()> {
    crate::userdata::save_history(crate::userdata::HistoryRecord {
        id: Some(id),
        kind: "dictation",
        text,
        audio_id,
        duration_s: Some(duration_s),
        images: None,
        context: crate::userdata::HistoryContext::from_app(None),
    })
}

/// Joins recovered pieces: speech runs on, inserted text stands apart.
fn join_pieces(parts: &[(bool, String)]) -> String {
    let mut out = String::new();
    let mut prev_spoken = None;
    for (spoken, text) in parts.iter().filter(|(_, t)| !t.trim().is_empty()) {
        if let Some(prev) = prev_spoken {
            out.push_str(if prev && *spoken { " " } else { "\n\n" });
        }
        out.push_str(text.trim());
        prev_spoken = Some(*spoken);
    }
    out
}

enum Step {
    /// In the history now (or nothing to keep); the files can go.
    Done { saved: bool },
    /// Try again on a later pass.
    Later,
}

async fn recover_draft(draft: &mut Draft, stt: &dyn SttProvider) -> anyhow::Result<Step> {
    let last_audio = draft.audio_ids().last().map(str::to_string);
    let history_id = draft
        .history_id
        .clone()
        .or_else(|| last_audio.clone())
        .unwrap_or_else(|| draft.id.clone());
    for audio_id in draft.audio_ids() {
        restore_recording(audio_id)?;
    }
    if crate::userdata::history_has_id(&history_id)? {
        return Ok(Step::Done { saved: false });
    }
    let duration_s: f64 = draft
        .pieces
        .iter()
        .map(|piece| match piece {
            DraftPiece::Spoken { duration_s, .. } => *duration_s,
            DraftPiece::Inserted { .. } => 0.0,
        })
        .sum();
    let text = match draft.text.clone() {
        Some(text) => text,
        None => {
            let mut parts = Vec::new();
            for i in 0..draft.pieces.len() {
                let (audio_id, known) = match &draft.pieces[i] {
                    DraftPiece::Inserted { text } => {
                        parts.push((false, text.clone()));
                        continue;
                    }
                    DraftPiece::Spoken { audio_id, text, .. } => (audio_id.clone(), text.clone()),
                };
                let heard = match known {
                    Some(text) => text,
                    None => {
                        match crate::userdata::read_recording_wav(&audio_id) {
                            Some(wav) => match transcribe(stt, wav).await {
                                Ok(heard) => {
                                    let heard = heard.unwrap_or_default();
                                    draft.set_transcript(&audio_id, &heard);
                                    // Keep what is known, in case a later piece fails.
                                    if let Err(e) = draft.save() {
                                        eprintln!("[recovery] draft save failed: {e}");
                                    }
                                    heard
                                }
                                Err(e) => {
                                    eprintln!("[recovery] transcription failed audio_id={audio_id}: {e:#}");
                                    return Ok(Step::Later);
                                }
                            },
                            None => {
                                eprintln!("[recovery] audio missing audio_id={audio_id}");
                                String::new()
                            }
                        }
                    }
                };
                parts.push((true, heard));
            }
            join_pieces(&parts)
        }
    };
    if text.trim().is_empty() {
        return Ok(Step::Done { saved: false });
    }
    save_recovered(&history_id, &text, last_audio.as_deref(), duration_s)?;
    Ok(Step::Done { saved: true })
}

/// A checkpoint no draft knows about: speech from a session that crashed
/// mid-recording.
async fn recover_checkpoint(audio_id: &str, stt: &dyn SttProvider) -> anyhow::Result<Step> {
    let pcm = fs::read(checkpoint_path(audio_id))?;
    if pcm.len() < 2 {
        // The disk was full all along: no speech, and no empty recording.
        return Ok(Step::Done { saved: false });
    }
    let (wav, duration_s) = pcm_to_wav(&pcm)?;
    // Only the segment whose audio id is the row's id (a dictation's last one)
    // is recognised here: an earlier segment of a dictation with a pause,
    // whose draft a full disk kept off disk, still comes back as a second
    // row. Known limitation; recognising it needs the row to list every
    // segment (follow-up).
    if crate::userdata::history_has_id(audio_id)? {
        // The dictation is in the history; only its draft could not be
        // written (a full disk). Its recording may be all that is missing.
        if !crate::userdata::recording_exists(audio_id) {
            crate::userdata::save_recording_wav(audio_id, &wav)?;
        }
        return Ok(Step::Done { saved: false });
    }
    crate::userdata::save_recording_wav(audio_id, &wav)?;
    match transcribe(stt, wav).await {
        Ok(Some(text)) if !text.is_empty() => {
            save_recovered(audio_id, &text, Some(audio_id), duration_s)?;
            Ok(Step::Done { saved: true })
        }
        // No words: the recording is kept, nothing goes to the history.
        Ok(_) => Ok(Step::Done { saved: false }),
        Err(e) => {
            eprintln!("[recovery] transcription failed audio_id={audio_id}: {e:#}");
            Ok(Step::Later)
        }
    }
}

/// Turns every recovery file no live session owns into history rows. Runs
/// one pass at a time; a pass that finds another running returns at once.
pub async fn recover_pending(stt: &dyn SttProvider) -> Recovered {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    struct Pass;
    impl Drop for Pass {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    if RUNNING.swap(true, Ordering::Acquire) {
        return Recovered::default();
    }
    let _pass = Pass;
    let report = recover_files(stt).await;
    // A pass that wrote no row still puts in the rows a full disk refused,
    // once there is room again.
    let _ = crate::userdata::flush_unsaved_history();
    report
}

async fn recover_files(stt: &dyn SttProvider) -> Recovered {
    let mut report = Recovered::default();
    let entries = match fs::read_dir(dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return report,
        Err(e) => {
            eprintln!("[recovery] cannot read {}: {e}", dir().display());
            return report;
        }
    };
    let mut drafts = Vec::new();
    let mut checkpoints = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if is_owned(&path) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_suffix(".json") {
            drafts.push((id.to_string(), path));
        } else if let Some(id) = name.strip_suffix(".pcm") {
            checkpoints.push(id.to_string());
        } else if name.ends_with(".json.tmp") && !is_owned(&path.with_extension("")) {
            // A draft save cut short by a crash; the draft itself is intact.
            let _ = fs::remove_file(&path);
        }
    }
    drafts.sort();
    checkpoints.sort();

    let mut claimed: HashSet<String> = HashSet::new();
    for (id, path) in drafts {
        let mut draft: Draft = match fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|body| Ok(serde_json::from_slice(&body)?))
        {
            Ok(draft) => draft,
            Err(e) => {
                eprintln!("[recovery] unreadable draft {id}: {e:#}");
                report.pending += 1;
                continue;
            }
        };
        claimed.extend(draft.audio_ids().map(str::to_string));
        match recover_draft(&mut draft, stt).await {
            Ok(Step::Done { saved }) => {
                if saved {
                    report.dictations += 1;
                    eprintln!(
                        "[recovery] recovered draft={} pieces={}",
                        draft.id,
                        draft.pieces.len()
                    );
                }
                for audio_id in draft.audio_ids() {
                    discard_checkpoint(audio_id);
                }
                if let Err(e) = fs::remove_file(&path) {
                    eprintln!("[recovery] cannot remove draft {id}: {e}");
                }
            }
            Ok(Step::Later) => report.pending += 1,
            Err(e) => {
                eprintln!("[recovery] draft {id} failed: {e:#}");
                report.pending += 1;
            }
        }
    }
    for audio_id in checkpoints.iter().filter(|id| !claimed.contains(*id)) {
        match recover_checkpoint(audio_id, stt).await {
            Ok(Step::Done { saved }) => {
                if saved {
                    report.dictations += 1;
                    eprintln!("[recovery] recovered checkpoint audio_id={audio_id}");
                }
                discard_checkpoint(audio_id);
            }
            Ok(Step::Later) => report.pending += 1,
            Err(e) => {
                eprintln!("[recovery] checkpoint {audio_id} failed: {e:#}");
                report.pending += 1;
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stt::tests::{transcript, ScriptedStt};
    use std::process::Command;

    const CHILD: &str = "BOLO_TEST_RECOVERY_CHILD";

    /// One second of a synthetic 220 Hz tone.
    fn tone() -> Vec<i16> {
        (0..PIPELINE_SAMPLE_RATE)
            .map(|i| {
                let t = i as f32 / PIPELINE_SAMPLE_RATE as f32;
                ((t * 220.0 * std::f32::consts::TAU).sin() * 8000.0) as i16
            })
            .collect()
    }

    fn scratch_home(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "bolo-recovery-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&home).unwrap();
        home
    }

    /// Runs `test` in a child process with its own HOME, in `mode`.
    fn child(test: &str, home: &Path, mode: &str) -> std::process::Output {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("recovery::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, mode)
            .env("HOME", home)
            .output()
            .unwrap()
    }

    fn recover(answers: Vec<&str>) -> Recovered {
        let stt = ScriptedStt::new(answers.into_iter().map(transcript).collect());
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(recover_pending(&stt))
    }

    fn history(home: &Path) -> Vec<serde_json::Value> {
        fs::read_to_string(home.join(".local/share/bolo/history.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn wav_samples(path: &Path) -> Vec<i16> {
        fs::read(path).unwrap()[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A disk with `room` bytes left; every write is counted.
    #[derive(Clone, Default)]
    struct FakeDisk(std::sync::Arc<Mutex<FakeState>>);

    #[derive(Default)]
    struct FakeState {
        data: Vec<u8>,
        room: usize,
        tries: usize,
    }

    impl FakeDisk {
        fn with_room(room: usize) -> Self {
            let disk = Self::default();
            disk.set_room(room);
            disk
        }
        fn set_room(&self, room: usize) {
            self.0.lock().unwrap().room = room;
        }
        fn data(&self) -> Vec<u8> {
            self.0.lock().unwrap().data.clone()
        }
        fn tries(&self) -> usize {
            self.0.lock().unwrap().tries
        }
        fn checkpoint(&self) -> Checkpoint {
            let disk = self.clone();
            Checkpoint::with_opener(
                new_audio_id(),
                Box::new(move |_| Ok(Box::new(disk.clone()) as Box<dyn Write + Send>)),
            )
        }
    }

    impl Write for FakeDisk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut state = self.0.lock().unwrap();
            state.tries += 1;
            if state.room == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = buf.len().min(state.room);
            state.data.extend_from_slice(&buf[..n]);
            state.room -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn a_checkpoint_catches_up_in_order_once_the_disk_has_room() {
        let speech = tone();
        let (a, rest) = speech.split_at(4000);
        let (b, c) = rest.split_at(4000);
        // Room for a byte and a half of a sample, then a full disk.
        let disk = FakeDisk::with_room(3);
        let mut checkpoint = disk.checkpoint();
        let t0 = Instant::now();
        checkpoint.append_at(a, t0);
        assert_eq!(disk.data().len(), 3);

        disk.set_room(usize::MAX);
        // Before its retry time the checkpoint only queues.
        checkpoint.append_at(b, t0 + RETRY_FIRST / 2);
        assert_eq!(disk.data().len(), 3);
        checkpoint.append_at(c, t0 + RETRY_FIRST);
        assert_eq!(disk.data(), bytes(&speech), "every sample, in order");
    }

    #[test]
    fn a_full_disk_is_tried_less_often_but_at_least_every_few_seconds() {
        let disk = FakeDisk::with_room(0);
        let mut checkpoint = disk.checkpoint();
        let t0 = Instant::now();
        let chunk = Duration::from_millis(32);
        let mut sent = Vec::new();
        let mut last_try = t0;
        let mut longest_wait = Duration::ZERO;
        for i in 0..(60_000 / 32) {
            let now = t0 + chunk * i;
            let tries = disk.tries();
            checkpoint.append_at(&[i as i16; 512], now);
            sent.extend(bytes(&[i as i16; 512]));
            if disk.tries() > tries {
                longest_wait = longest_wait.max(now - last_try);
                last_try = now;
            }
        }
        assert!(longest_wait <= RETRY_LAST + chunk, "{longest_wait:?}");
        assert!(disk.tries() <= 25, "{} tries in a minute", disk.tries());

        // Space is back: the next try writes all of it.
        disk.set_room(usize::MAX);
        let now = t0 + Duration::from_secs(60) + RETRY_LAST;
        checkpoint.append_at(&[7; 512], now);
        sent.extend(bytes(&[7; 512]));
        assert_eq!(disk.data(), sent);
    }

    #[test]
    fn a_handed_over_checkpoint_writes_what_waits_for_a_retry() {
        let disk = FakeDisk::with_room(0);
        let mut checkpoint = disk.checkpoint();
        checkpoint.append_at(&tone(), Instant::now());
        disk.set_room(usize::MAX);
        checkpoint.hand_over();
        assert_eq!(disk.data(), bytes(&tone()));
    }

    #[test]
    fn speech_heard_once_a_full_disk_has_room_again_is_checkpointed() {
        const TEST: &str = "speech_heard_once_a_full_disk_has_room_again_is_checkpointed";
        if std::env::var(CHILD).as_deref() == Ok("full-disk") {
            let speech = tone();
            let (before, after) = speech.split_at(speech.len() / 2);
            let mut checkpoint = Checkpoint::new("rec_2000".to_string());
            crate::userdata::full_disk::limit_file_size(Some(0));
            for chunk in before.chunks(512) {
                checkpoint.append(chunk);
            }
            crate::userdata::full_disk::limit_file_size(None);
            std::thread::sleep(RETRY_FIRST * 2);
            for chunk in after.chunks(512) {
                checkpoint.append(chunk);
            }
            // Killed mid-dictation: only what the retries wrote is on disk.
            Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()
                .unwrap();
            unreachable!("SIGKILL ends the process");
        }
        let home = scratch_home("full-disk");
        let out = child(TEST, &home, "full-disk");
        assert!(!out.status.success(), "the recording child must be killed");
        let pcm = home.join(".local/share/bolo/recovery/rec_2000.pcm");
        assert_eq!(
            fs::metadata(&pcm).map(|m| m.len()).unwrap_or(0),
            tone().len() as u64 * 2,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn speech_checkpointed_before_a_crash_is_recovered_after_restart() {
        const TEST: &str = "speech_checkpointed_before_a_crash_is_recovered_after_restart";
        const WORDS: &str = "Words from before the crash.";
        match std::env::var(CHILD).as_deref() {
            Ok("record") => {
                let mut checkpoint = Checkpoint::new("rec_1000".to_string());
                for chunk in tone().chunks(512) {
                    checkpoint.append(chunk);
                }
                // The daemon is killed mid-dictation: nothing is dropped or flushed.
                Command::new("kill")
                    .args(["-KILL", &std::process::id().to_string()])
                    .status()
                    .unwrap();
                unreachable!("SIGKILL ends the process");
            }
            Ok("recover") => {
                let report = recover(vec![WORDS]);
                println!(
                    "dictations={} pending={}",
                    report.dictations, report.pending
                );
                return;
            }
            _ => {}
        }
        let home = scratch_home("crash");
        let crashed = child(TEST, &home, "record");
        assert!(!crashed.status.success(), "the recording child must crash");

        let recovery = home.join(".local/share/bolo/recovery");
        let pcm = recovery.join("rec_1000.pcm");
        assert_eq!(mode_of(&recovery), 0o700);
        assert_eq!(mode_of(&pcm), 0o600);
        assert_eq!(fs::metadata(&pcm).unwrap().len(), tone().len() as u64 * 2);

        let restarted = child(TEST, &home, "recover");
        let out = String::from_utf8_lossy(&restarted.stdout);
        assert!(
            restarted.status.success(),
            "{out}\n{}",
            String::from_utf8_lossy(&restarted.stderr)
        );
        assert!(out.contains("dictations=1 pending=0"), "{out}");
        let rows = history(&home);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], WORDS);
        assert_eq!(rows[0]["id"], "rec_1000");
        assert_eq!(rows[0]["audio_id"], "rec_1000");
        assert_eq!(rows[0]["duration_s"], 1.0);
        let wav = home.join(".local/share/bolo/recordings/rec_1000.wav");
        assert_eq!(wav_samples(&wav), tone());
        assert!(!pcm.exists());
        // Logs carry ids and counts, never the words.
        assert!(!String::from_utf8_lossy(&restarted.stderr).contains(WORDS));

        // A second pass finds nothing left and adds no duplicate.
        let again = child(TEST, &home, "recover");
        assert!(String::from_utf8_lossy(&again.stdout).contains("dictations=0 pending=0"));
        assert_eq!(history(&home).len(), 1);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failed_session_is_recovered_once_released_and_not_before() {
        const TEST: &str = "a_failed_session_is_recovered_once_released_and_not_before";
        if std::env::var(CHILD).as_deref() == Ok("run") {
            // A session: speech, then text copied during a pause, then speech.
            let mut draft = Draft::start();
            for id in ["rec_2000", "rec_2001"] {
                let wav = crate::stt::groq::encode_wav_bytes(&tone()).unwrap();
                crate::userdata::save_recording_wav(id, &wav).unwrap();
            }
            draft.push_spoken("rec_2000", 1.0).unwrap();
            draft.push_inserted("let x = 1;").unwrap();
            draft.push_spoken("rec_2001", 1.0).unwrap();
            // The first piece's transcript arrived before the engine stalled.
            draft.set_transcript("rec_2000", "First part.");
            draft.save().unwrap();
            // While the session is live, recovery leaves it alone.
            assert_eq!(recover(vec!["Second part."]), Recovered::default());
            draft.release();
            // A pass whose engine still fails keeps it for later.
            assert_eq!(
                recover(vec![]),
                Recovered {
                    dictations: 0,
                    pending: 1
                }
            );
            assert_eq!(
                recover(vec!["Second part."]),
                Recovered {
                    dictations: 1,
                    pending: 0
                }
            );
            return;
        }
        let home = scratch_home("failed");
        let out = child(TEST, &home, "run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = history(&home);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], "First part.\n\nlet x = 1;\n\nSecond part.");
        assert_eq!(rows[0]["id"], "rec_2001");
        assert_eq!(rows[0]["duration_s"], 2.0);
        let left: Vec<_> = fs::read_dir(home.join(".local/share/bolo/recovery"))
            .unwrap()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_draft_already_in_history_is_not_added_twice() {
        const TEST: &str = "a_draft_already_in_history_is_not_added_twice";
        if std::env::var(CHILD).as_deref() == Ok("run") {
            // Crashed between the history write and removing the draft.
            let mut draft = Draft::start();
            draft.push_spoken("rec_3000", 1.0).unwrap();
            draft.finish("Saved once.", "rec_3000").unwrap();
            crate::userdata::save_history(crate::userdata::HistoryRecord {
                id: Some("rec_3000"),
                kind: "dictation",
                text: "Saved once.",
                audio_id: Some("rec_3000"),
                duration_s: Some(1.0),
                images: None,
                context: crate::userdata::HistoryContext::from_app(None),
            })
            .unwrap();
            draft.release();
            assert_eq!(recover(vec![]), Recovered::default());
            return;
        }
        let home = scratch_home("dedupe");
        let out = child(TEST, &home, "run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(history(&home).len(), 1);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_empty_checkpoint_a_full_disk_left_makes_no_empty_recording() {
        const TEST: &str = "an_empty_checkpoint_a_full_disk_left_makes_no_empty_recording";
        if std::env::var(CHILD).as_deref() == Ok("run") {
            // The disk was full all along: the file was created, nothing more.
            private_dir().unwrap();
            fs::write(checkpoint_path("rec_4000"), b"").unwrap();
            // A draft whose speech is only that empty checkpoint, with its text.
            let mut draft = Draft::start();
            draft.push_spoken("rec_4001", 1.0).unwrap();
            fs::write(checkpoint_path("rec_4001"), b"").unwrap();
            draft.finish("Said on a full disk.", "rec_4001").unwrap();
            draft.release();
            let stt = ScriptedStt::new(vec![]);
            let report = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(recover_pending(&stt));
            assert_eq!(report.dictations, 1);
            assert!(
                stt.calls.lock().unwrap().is_empty(),
                "no speech to transcribe"
            );
            return;
        }
        let home = scratch_home("empty-checkpoint");
        let out = child(TEST, &home, "run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = home.join(".local/share/bolo");
        assert!(!data.join("recordings/rec_4000.wav").exists());
        assert!(!data.join("recordings/rec_4001.wav").exists());
        assert_eq!(fs::read_dir(data.join("recovery")).unwrap().count(), 0);
        let rows = history(&home);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], "Said on a full disk.");
        fs::remove_dir_all(home).unwrap();
    }

    /// A dictation of one segment: its checkpoint is the last, id-bearing
    /// segment, whose audio id is the history row's id.
    #[test]
    fn the_checkpoint_of_a_single_segment_dictation_already_in_history_only_restores_its_recording()
    {
        const TEST: &str =
            "the_checkpoint_of_a_single_segment_dictation_already_in_history_only_restores_its_recording";
        if std::env::var(CHILD).as_deref() == Ok("run") {
            // Saved to the history, but its draft and recording were not
            // written: the disk was full.
            crate::userdata::save_history(crate::userdata::HistoryRecord {
                id: Some("rec_5000"),
                kind: "dictation",
                text: "Saved on a full disk.",
                audio_id: Some("rec_5000"),
                duration_s: Some(1.0),
                images: None,
                context: crate::userdata::HistoryContext::from_app(None),
            })
            .unwrap();
            let mut checkpoint = Checkpoint::new("rec_5000".to_string());
            checkpoint.append(&tone());
            checkpoint.hand_over();
            discard_checkpoint_ownership("rec_5000");
            let stt = ScriptedStt::new(vec![transcript("Heard again.")]);
            let report = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(recover_pending(&stt));
            assert_eq!(report, Recovered::default());
            assert!(stt.calls.lock().unwrap().is_empty());
            return;
        }
        let home = scratch_home("checkpoint-in-history");
        let out = child(TEST, &home, "run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows = history(&home);
        assert_eq!(rows.len(), 1, "no second row for the same dictation");
        assert_eq!(rows[0]["text"], "Saved on a full disk.");
        let wav = home.join(".local/share/bolo/recordings/rec_5000.wav");
        assert_eq!(wav_samples(&wav), tone());
        fs::remove_dir_all(home).unwrap();
    }

    /// A finished session would release its draft and files; this one had none.
    fn discard_checkpoint_ownership(audio_id: &str) {
        disown(&checkpoint_path(audio_id));
    }

    #[test]
    fn audio_ids_are_unique_within_a_millisecond() {
        let ids: HashSet<String> = (0..1000).map(|_| new_audio_id()).collect();
        assert_eq!(ids.len(), 1000);
    }

    #[test]
    fn recovered_pieces_join_speech_with_spaces_and_set_inserts_apart() {
        let parts = [
            (true, "One.".to_string()),
            (true, " Two. ".to_string()),
            (false, "code()".to_string()),
            (true, String::new()),
            (true, "Three.".to_string()),
        ];
        assert_eq!(join_pieces(&parts), "One. Two.\n\ncode()\n\nThree.");
    }
}
