//! User-editable data files under ~/.config/bolo — the "settings box" until
//! a real UI exists. Read fresh on every use so edits apply without a
//! daemon restart.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub fn config_dir() -> PathBuf {
    // HOME-based, not XDG_CONFIG_HOME: snap-spawned shells pollute XDG vars.
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/bolo")
}

/// ~/.local/share/bolo — models, venv, history, scratchpad.
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/bolo")
}

// ---- dictation history (jsonl, one {id, ts, kind, text, audio_id, duration_s} per line) ----

pub fn history_path() -> PathBuf {
    data_dir().join("history.jsonl")
}

pub fn recordings_dir() -> PathBuf {
    data_dir().join("recordings")
}

pub fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

/// Audio a local decoder must read from a file while it works. Owner-only,
/// unlike the shared system temp directory.
pub fn private_tmp_dir() -> PathBuf {
    data_dir().join("tmp")
}

/// Creates `dir` if needed and makes it owner-only (0700), tightening a
/// directory an older build created with the default mode.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Writes `bytes` to `path` as an owner-only (0600) file in an owner-only
/// directory, replacing any earlier contents.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` applies only to a new file; an older one keeps its own.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

pub fn create_private_session_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

pub fn save_recording_wav(id: &str, wav_bytes: &[u8]) -> std::io::Result<PathBuf> {
    save_recording_wav_in(&recordings_dir(), id, wav_bytes)
}

fn save_recording_wav_in(dir: &Path, id: &str, wav_bytes: &[u8]) -> std::io::Result<PathBuf> {
    let path = dir.join(format!("{id}.wav"));
    replace_private_file(&path, wav_bytes)?;
    Ok(path)
}

/// Writes `bytes` to `path` as an owner-only (0600) file in an owner-only
/// directory, all or nothing: they go to a temporary file beside it, renamed
/// over `path` only once they are all on disk. A failed write (a full disk)
/// leaves `path` as it was and removes the temporary file.
pub fn replace_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_private_file_via(path, |mut file| file.write_all(bytes))
}

fn replace_private_file_via(
    path: &Path,
    write: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a file path: {}", path.display()),
        ));
    };
    ensure_private_dir(dir)?;
    let temp = dir.join(format!(
        ".{}.{}-{}.partial",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        write(&file)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = remove_if_present(&temp);
    }
    written
}

/// Test help: a process whose files cannot grow past a size, so its writes
/// stop part way exactly as they do on a full disk (`EFBIG`, not `ENOSPC`).
#[cfg(test)]
pub(crate) mod full_disk {
    const CHILD: &str = "BOLO_TEST_FULL_DISK_CHILD";

    /// In the test process: runs `test` (its full path) again in a child
    /// process, asserts it passed there, and returns true. In that child:
    /// returns false, and the caller runs the test body.
    pub fn ran_in_child(test: &str) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{test} failed in its child:\n{log}");
        assert!(log.contains("1 passed"), "{test} did not run:\n{log}");
        true
    }

    /// No file may grow past `bytes` from now on; `None` lifts the limit.
    pub fn limit_file_size(bytes: Option<u64>) {
        // SAFETY: plain libc calls on valid, owned rlimit values.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let mut limit = std::mem::zeroed::<libc::rlimit>();
            assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
            limit.rlim_cur = bytes.map_or(limit.rlim_max, |b| b.min(limit.rlim_max));
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_full_disk_never_leaves_a_cut_off_recording_under_its_name() {
        const TEST: &str =
            "userdata::tests::a_full_disk_never_leaves_a_cut_off_recording_under_its_name";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = std::env::temp_dir()
            .join(format!("bolo-full-disk-rec-{}", std::process::id()))
            .join("recordings");
        let _ = std::fs::remove_dir_all(&dir);
        full_disk::limit_file_size(Some(1000));
        let saved = save_recording_wav_in(&dir, "rec_1", &[7u8; 4000]);
        full_disk::limit_file_size(None);
        assert!(saved.is_err(), "the write must fail on the full disk");
        assert!(
            !dir.join("rec_1.wav").exists(),
            "a cut-off recording was left under its final name"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn private_session_directory_has_private_mode() {
        let path =
            std::env::temp_dir().join(format!("bolo-private-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        create_private_session_dir(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_dir_all(path).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn recordings_are_owner_only() {
        let root = std::env::temp_dir().join(format!("bolo-private-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("recordings");
        let path = save_recording_wav_in(&dir, "rec_1", b"RIFF").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"RIFF");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A writer that gets `room` bytes onto the disk, then finds it full.
    fn write_until_full(mut file: &File, bytes: &[u8], room: usize) -> io::Result<()> {
        file.write_all(&bytes[..room])?;
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }

    #[test]
    fn a_recording_cut_short_by_a_full_disk_leaves_no_file_behind() {
        let root = std::env::temp_dir().join(format!("bolo-full-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("recordings");
        let path = dir.join("rec_1.wav");
        let wav = vec![7u8; 4000];

        let err =
            replace_private_file_via(&path, |file| write_until_full(file, &wav, 1000)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
        assert!(
            !path.exists(),
            "no truncated recording under its final name"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "no temp file left"
        );

        // An earlier recording under that name is kept whole.
        save_recording_wav_in(&dir, "rec_1", &wav).unwrap();
        replace_private_file_via(&path, |file| write_until_full(file, &[1u8; 4000], 10))
            .unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), wav);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_older_open_recordings_folder_is_made_owner_only() {
        let root = std::env::temp_dir().join(format!("bolo-open-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("recordings");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = dir.join("rec_0.wav");
        std::fs::write(&old, b"old").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();

        let path = save_recording_wav_in(&dir, "rec_0", b"new").unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Whether the recording `id` is saved.
pub fn recording_exists(id: &str) -> bool {
    recordings_dir().join(format!("{id}.wav")).is_file()
}

pub fn read_recording_wav(id: &str) -> Option<Vec<u8>> {
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
        .collect();
    let filename = if safe_id.ends_with(".wav") {
        safe_id
    } else {
        format!("{safe_id}.wav")
    };
    let path = recordings_dir().join(filename);
    std::fs::read(path).ok()
}

pub fn save_groq_api_key(key: &str) -> std::io::Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("groq_api_key.txt"), key.trim())
}

pub fn read_saved_groq_api_key() -> Option<String> {
    let path = config_dir().join("groq_api_key.txt");
    if let Ok(content) = std::fs::read_to_string(path) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn save_openrouter_api_key(key: &str) -> std::io::Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("openrouter_api_key.txt"), key.trim())
}

pub fn read_saved_openrouter_api_key() -> Option<String> {
    let path = config_dir().join("openrouter_api_key.txt");
    if let Ok(content) = std::fs::read_to_string(path) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

#[derive(serde::Serialize)]
pub struct HistoryContext<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<&'a str>,
    /// UTF-8 byte offsets in the stored text, at the start of later speech pieces.
    #[serde(skip_serializing_if = "<[usize]>::is_empty")]
    pub piece_breaks: &'a [usize],
}

impl<'a> HistoryContext<'a> {
    pub fn from_app(app: Option<&'a crate::vocab::ActiveApp>) -> Self {
        Self {
            app: app.and_then(|app| app.name.as_deref()),
            bundle_id: app.and_then(|app| app.bundle_id.as_deref()),
            piece_breaks: &[],
        }
    }
}

#[derive(serde::Serialize)]
struct HistoryEntry<'a> {
    id: &'a str,
    ts: u64,
    kind: &'a str,
    text: &'a str,
    audio_id: Option<&'a str>,
    duration_s: Option<f64>,
    images: Option<Vec<String>>,
    #[serde(flatten)]
    context: HistoryContext<'a>,
}

// Lock a separate inode because replacing the history leaves open descriptors
// to its old inode valid. All history mutations take this lock.
fn lock_history(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("history.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// One history row to write. `id` defaults to `audio_id`, then to a fresh id.
pub struct HistoryRecord<'a> {
    pub id: Option<&'a str>,
    pub kind: &'a str,
    pub text: &'a str,
    pub audio_id: Option<&'a str>,
    pub duration_s: Option<f64>,
    pub images: Option<&'a [PathBuf]>,
    pub context: HistoryContext<'a>,
}

/// Appends a row to the history, reporting a failed write to the caller.
pub fn save_history(record: HistoryRecord<'_>) -> io::Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let generated_id = format!("rec_{}", now.as_millis());
    let entry = HistoryEntry {
        id: record.id.or(record.audio_id).unwrap_or(&generated_id),
        ts: now.as_secs(),
        kind: record.kind,
        text: record.text,
        audio_id: record.audio_id,
        duration_s: record.duration_s,
        images: record.images.map(|paths| {
            paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect()
        }),
        context: record.context,
    };
    append_history_entry(&data_dir(), &entry)
}

/// Whether the history already has a row with this id. A missing history
/// file has none.
pub fn history_has_id(id: &str) -> io::Result<bool> {
    match read_history_rows(&history_path()) {
        Ok((rows, _)) => Ok(rows.iter().any(|row| row.bolo_id.as_deref() == Some(id))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// A row a failed write (a full disk) kept out of the history, as its line.
struct UnsavedRow {
    id: String,
    line: Vec<u8>,
}

/// At most this many rows wait for each history file; past it the oldest go.
const MAX_UNSAVED_ROWS: usize = 1000;

/// Rows each history file could not take, oldest first. The next write to
/// that history adds them first, in order, and [`flush_unsaved_history`] adds
/// them without a new row, so a dictation a full disk refused goes in once
/// there is space again (while this Bolo runs, or as it quits).
static UNSAVED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Vec<UnsavedRow>>>,
> = std::sync::LazyLock::new(Default::default);

/// How many dictations wait to go into the history.
pub fn unsaved_history_rows() -> usize {
    unsaved_history_rows_in(&data_dir())
}

fn unsaved_history_rows_in(dir: &Path) -> usize {
    UNSAVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(dir)
        .map_or(0, Vec::len)
}

fn append_history_entry(dir: &Path, entry: &HistoryEntry<'_>) -> io::Result<()> {
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = unsaved.entry(dir.to_path_buf()).or_default();
    // This row stands for any earlier attempt at it (recovery adds a
    // dictation again under the same id).
    waiting.retain(|row| row.id != entry.id);
    waiting.push(UnsavedRow {
        id: entry.id.to_string(),
        line,
    });
    let written = (|| {
        let _lock = lock_history(dir)?;
        write_waiting_rows(dir, waiting, true)
    })();
    if waiting.len() > MAX_UNSAVED_ROWS {
        let dropped = waiting.len() - MAX_UNSAVED_ROWS;
        eprintln!("[history] {dropped} unsaved row(s) dropped: too many waiting");
        waiting.drain(..dropped);
    }
    if waiting.is_empty() {
        unsaved.remove(dir);
    } else if let Err(e) = &written {
        eprintln!(
            "[history] save failed, {} row(s) waiting for the next write: {e}",
            waiting.len()
        );
    }
    written
}

/// Puts the rows waiting for the history in, with no new row. An error
/// leaves the rest waiting ([`unsaved_history_rows`] counts them).
pub fn flush_unsaved_history() -> io::Result<()> {
    flush_unsaved_history_in(&data_dir())
}

fn flush_unsaved_history_in(dir: &Path) -> io::Result<()> {
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(waiting) = unsaved.get_mut(dir) else {
        return Ok(());
    };
    let written = (|| {
        let _lock = lock_history(dir)?;
        write_waiting_rows(dir, waiting, false)
    })();
    if waiting.is_empty() {
        unsaved.remove(dir);
    }
    written
}

/// Appends the waiting rows in order, each removed once it is in. Earlier
/// rows the history already has (recovery added them) are not added again;
/// `new_row`: the last one is being written now, so it goes in regardless.
fn write_waiting_rows(dir: &Path, waiting: &mut Vec<UnsavedRow>, new_row: bool) -> io::Result<()> {
    let path = dir.join("history.jsonl");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    if waiting.len() > usize::from(new_row) {
        let (rows, _) = read_history_rows(&path)?;
        let have: std::collections::HashSet<_> =
            rows.into_iter().filter_map(|row| row.bolo_id).collect();
        let newest = waiting.len() - 1;
        let mut i = 0;
        waiting.retain(|row| {
            i += 1;
            (new_row && i - 1 == newest) || !have.contains(&row.id)
        });
    }
    while let Some(row) = waiting.first() {
        append_whole_line(&file, &row.line, &file)?;
        waiting.remove(0);
    }
    Ok(())
}

/// Appends `line` (newline included) to the history as a line of its own,
/// whole or not at all, through `out` (the file itself, except in tests). A
/// write the disk cuts short is taken back; a half line an older build left
/// at the end is closed first, so the new row is never glued to it.
fn append_whole_line(file: &File, line: &[u8], mut out: impl Write) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    let len = file.metadata()?.len();
    let mut last = [0u8; 1];
    let open_line = len > 0 && (file.read_at(&mut last, len - 1)? == 0 || last[0] != b'\n');
    let mut bytes = Vec::with_capacity(line.len() + 1);
    if open_line {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(line);
    let written = out.write_all(&bytes).and_then(|()| out.flush());
    if written.is_err() {
        if let Err(e) = file.set_len(len) {
            eprintln!("[history] cannot take back a partly written row: {e}");
        }
    }
    written
}

/// One history line as JSON. A line that does not parse may be a row glued
/// to the half line a full disk left before it (older builds did that): the
/// row is read from where it starts. Rows start with their `id`, and that
/// text cannot occur inside a JSON string, where its quotes are escaped.
fn parse_history_line(raw: &str) -> Option<serde_json::Value> {
    const ROW_START: &str = "{\"id\":";
    if let Ok(val) = serde_json::from_str(raw) {
        return Some(val);
    }
    raw.match_indices(ROW_START)
        .filter(|(at, _)| *at > 0)
        .find_map(|(at, _)| serde_json::from_str(&raw[at..]).ok())
}

pub fn read_history(max: usize) -> Vec<serde_json::Value> {
    read_history_in(&data_dir(), max)
}

/// The last `max` rows that parse, oldest first. Only those rows are parsed,
/// from the end of the file, so a long history costs a read, not a full parse.
fn read_history_in(dir: &Path, max: usize) -> Vec<serde_json::Value> {
    let bytes = std::fs::read(dir.join("history.jsonl")).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let mut rows = Vec::with_capacity(max.min(1024));
    // Numbered from the start of the file: the invented `hist_<ts>_<line>`
    // ids must match the ones deletion computes.
    let lines = text.lines().count();
    for (back, l) in text.lines().rev().enumerate() {
        let i = lines - 1 - back;
        if rows.len() == max {
            break;
        }
        let Some(mut val) = parse_history_line(l) else {
            continue;
        };
        if val.get("id").is_none() || val["id"].is_null() {
            let ts = val.get("ts").and_then(|t| t.as_u64()).unwrap_or(0);
            val["id"] = serde_json::json!(format!("hist_{ts}_{i}"));
        }
        rows.push(val);
    }
    rows.reverse();
    rows
}

/// A cheap token that changes whenever the history file does: appends grow it
/// and deletions replace it with a new file. Read from metadata only, so the
/// dashboard can poll it every second without reading the history.
pub fn history_rev() -> String {
    history_rev_in(&data_dir())
}

fn history_rev_in(dir: &Path) -> String {
    use std::os::unix::fs::MetadataExt;

    match fs::metadata(dir.join("history.jsonl")) {
        Ok(m) => format!("{}-{}-{}.{}", m.ino(), m.len(), m.mtime(), m.mtime_nsec()),
        Err(_) => "none".to_string(),
    }
}

/// The dashboard's poll: the current revision, plus the last `max` rows only
/// when the history changed since the revision the page already shows.
pub fn history_since(client_rev: &str, max: usize) -> (String, Option<Vec<serde_json::Value>>) {
    history_since_in(&data_dir(), client_rev, max)
}

fn history_since_in(
    dir: &Path,
    client_rev: &str,
    max: usize,
) -> (String, Option<Vec<serde_json::Value>>) {
    let rev = history_rev_in(dir);
    if rev == client_rev {
        return (rev, None);
    }
    let rows = read_history_in(dir, max);
    // A write between the two reads leaves the page one poll behind, never ahead.
    (rev, Some(rows))
}

/// What produced a history row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryKind {
    Dictation,
    Enhanced,
    Uploaded,
    /// A kind this build does not know; kept so readers never drop a row for it.
    Other(String),
}

impl HistoryKind {
    pub fn parse(s: &str) -> Self {
        match s {
            "dictation" => Self::Dictation,
            "enhanced" => Self::Enhanced,
            "uploaded" => Self::Uploaded,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Dictation => "dictation",
            Self::Enhanced => "enhanced",
            Self::Uploaded => "uploaded",
            Self::Other(s) => s,
        }
    }
}

/// One finished dictation as `history.jsonl` records it, typed. This is the one
/// reader of the history format for code that needs more than the dashboard's
/// loose JSON (the prompt library). It never invents ids: `bolo_id` is `None` for
/// the old rows that have none, because an invented `hist_<ts>_<line>` shifts
/// after any deletion.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    /// 0-based line in the file (blank lines count).
    pub line: usize,
    pub bolo_id: Option<String>,
    pub ts: u64,
    pub kind: HistoryKind,
    pub text: String,
    pub duration_s: Option<f64>,
    pub image_count: usize,
}

/// Parses `history.jsonl` text. Returns the usable rows and how many non-blank
/// lines were skipped (bad JSON such as a half-written last line, no `ts`, or no
/// text). Blank lines are neither rows nor skips.
pub fn parse_history_rows(content: &str) -> (Vec<HistoryRow>, usize) {
    let mut rows = Vec::new();
    let mut skipped = 0;
    for (line, raw) in content.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        match parse_history_row(line, raw) {
            Some(row) => rows.push(row),
            None => skipped += 1,
        }
    }
    (rows, skipped)
}

fn parse_history_row(line: usize, raw: &str) -> Option<HistoryRow> {
    let val = parse_history_line(raw)?;
    let ts = val.get("ts")?.as_u64()?;
    let text = val.get("text")?.as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(HistoryRow {
        line,
        bolo_id: val
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from),
        ts,
        kind: HistoryKind::parse(
            val.get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("dictation"),
        ),
        text: text.to_string(),
        duration_s: val.get("duration_s").and_then(|v| v.as_f64()),
        image_count: val
            .get("images")
            .and_then(|v| v.as_array())
            .map_or(0, |a| a.len()),
    })
}

/// Reads and parses a history file. A missing file is an `Err` (`NotFound`), so
/// callers can tell "no history" from "history was removed".
pub fn read_history_rows(path: &Path) -> std::io::Result<(Vec<HistoryRow>, usize)> {
    let bytes = std::fs::read(path)?;
    Ok(parse_history_rows(&String::from_utf8_lossy(&bytes)))
}

/// Removes one history row. Recordings are never deleted: the WAV a row points
/// at stays on disk. Rows may share an id, so `ts` and `text`, when given, must
/// match too; of the rows that match, only the newest goes.
pub fn delete_history_item(id: &str, ts: Option<u64>, text: Option<&str>) -> io::Result<bool> {
    delete_history_item_in(&data_dir(), id, ts, text)
}

fn delete_history_item_in(
    dir: &Path,
    id: &str,
    ts: Option<u64>,
    text: Option<&str>,
) -> io::Result<bool> {
    let _lock = lock_history(dir)?;
    let path = dir.join("history.jsonl");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let content = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = content.lines().collect();
    let Some(target) = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(i, l)| history_line_matches(*i, l, id, ts, text))
        .map(|(i, _)| i)
    else {
        return Ok(false);
    };
    lines.remove(target);
    let temp = stage_history_replacement(dir, &lines)?;
    if let Err(e) = fs::rename(&temp, &path) {
        let _ = remove_if_present(&temp);
        return Err(e);
    }
    Ok(true)
}

fn history_line_matches(
    line: usize,
    raw: &str,
    id: &str,
    ts: Option<u64>,
    text: Option<&str>,
) -> bool {
    let Some(val) = parse_history_line(raw) else {
        return false;
    };
    let row_ts = val.get("ts").and_then(|t| t.as_u64());
    let row_id = match val.get("id").and_then(|v| v.as_str()) {
        Some(row_id) => row_id.to_string(),
        None => format!("hist_{}_{line}", row_ts.unwrap_or(0)),
    };
    row_id == id
        && ts.is_none_or(|ts| row_ts == Some(ts))
        && text.is_none_or(|text| val.get("text").and_then(|v| v.as_str()) == Some(text))
}

/// Writes the replacement while the caller holds the history lock.
fn stage_history_replacement(dir: &Path, rows: &[&str]) -> io::Result<PathBuf> {
    let temp = dir.join("history.jsonl.tmp");
    // Clean up any file that a crashed writer left behind.
    remove_if_present(&temp)?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        let mut writer = io::BufWriter::new(file);
        for row in rows {
            writeln!(writer, "{row}")?;
        }
        writer.flush()?;
        writer.get_ref().sync_all()
    })();
    if let Err(e) = result {
        let _ = remove_if_present(&temp);
        return Err(e);
    }
    Ok(temp)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn clear_history() -> io::Result<()> {
    clear_history_in(&data_dir())
}

/// Drops every history row, those still waiting to go in too. Recordings are
/// never deleted, so the recordings folder is left alone.
fn clear_history_in(dir: &Path) -> io::Result<()> {
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    let _lock = lock_history(dir)?;
    remove_if_present(&dir.join("history.jsonl"))?;
    remove_if_present(&dir.join("history.jsonl.tmp"))?;
    unsaved.remove(dir);
    Ok(())
}

// ---- scratchpad ----

fn scratchpad_path() -> PathBuf {
    data_dir().join("scratchpad.md")
}

pub fn read_scratchpad() -> String {
    std::fs::read_to_string(scratchpad_path()).unwrap_or_default()
}

pub fn write_scratchpad(text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    std::fs::write(scratchpad_path(), text)
}

/// Rewrite a userdata file's body while keeping its leading # comment header.
pub fn write_keeping_comments(name: &str, body: &str) -> std::io::Result<()> {
    let path = config_dir().join(name);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let header: Vec<&str> = existing
        .lines()
        .take_while(|l| l.trim_start().starts_with('#'))
        .collect();
    let mut out = header.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(body.trim_end());
    out.push('\n');
    std::fs::write(&path, out)
}

const VOCAB_STARTER: &str = "\
# Bolo vocabulary — one term per line, exact spelling.
# These are fed to the speech-to-text engine so names and jargon come out
# right (e.g. Groq, Claude). Lines starting with # are ignored.
Groq
Claude
Bolo
";

const ENHANCE_STARTER: &str = "\
# Bolo enhance prompt — everything below the comment lines becomes the
# system prompt for the Enhance button. Describe the structure you want
# your enhanced prompts to follow. Leave only comments (or delete the
# file) to use the built-in default.
";

/// Create the starter files on first run so the user can discover and edit
/// them.
pub fn ensure_starter_files() {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    for (name, content) in [
        ("vocabulary.txt", VOCAB_STARTER),
        ("enhance_prompt.txt", ENHANCE_STARTER),
    ] {
        let path = dir.join(name);
        if !path.exists() && std::fs::write(&path, content).is_ok() {
            eprintln!("[userdata] created {}", path.display());
        }
    }
}

fn read_uncommented(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_dir().join(name)).ok()?;
    let body: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if body.is_empty() {
        None
    } else {
        Some(body.join("\n"))
    }
}

/// Sanitizes a vocabulary term so it does not contain dangling/trailing hyphens or
/// punctuation (such as `Bloc-inv.` or `Bloc-`) that can trigger whisper greedy
/// decoder early-exit or hallucinated single dash "-".
pub fn sanitize_vocabulary_term(term: &str) -> String {
    let trimmed = term.trim();
    let mut cleaned = trimmed.trim_matches(|c: char| {
        c == '-' || c == '.' || c == ',' || c == ':' || c == ';' || c.is_whitespace()
    });
    while cleaned.ends_with('-') || cleaned.ends_with('.') || cleaned.ends_with(',') {
        cleaned = cleaned.trim_end_matches(['-', '.', ',']);
    }
    while cleaned.starts_with('-') || cleaned.starts_with('.') || cleaned.starts_with(',') {
        cleaned = cleaned.trim_start_matches(['-', '.', ',']);
    }
    cleaned.to_string()
}

/// The glossary handed to every STT backend as a biasing prompt. Formatted
/// as a bare term list (reads like prior transcript, not an instruction):
/// whisper-style models can echo prompt text into the output on near-silent
/// audio, and a plain list keeps that failure mode small.
pub fn vocabulary_prompt() -> Option<String> {
    read_uncommented("vocabulary.txt").and_then(|terms| {
        let sanitized: Vec<String> = terms
            .lines()
            .map(sanitize_vocabulary_term)
            .filter(|t| !t.is_empty())
            .collect();
        if sanitized.is_empty() {
            None
        } else {
            Some(format!("{}.", sanitized.join(", ")))
        }
    })
}

/// Custom system prompt for Enhance, if the user wrote one.
pub fn enhance_prompt() -> Option<String> {
    read_uncommented("enhance_prompt.txt")
}

pub fn read_user_vocabulary_terms() -> Vec<String> {
    read_uncommented("vocabulary.txt")
        .map(|terms| {
            terms
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod vocabulary_tests {
    use super::*;

    #[test]
    fn test_sanitize_vocabulary_term_trailing_hyphens_and_tokens() {
        assert_eq!(sanitize_vocabulary_term("Bloc-inv."), "Bloc-inv");
        assert_eq!(sanitize_vocabulary_term("Bloc-"), "Bloc");
        assert_eq!(sanitize_vocabulary_term("-Bloc"), "Bloc");
        assert_eq!(sanitize_vocabulary_term("Bloc-."), "Bloc");
        assert_eq!(sanitize_vocabulary_term("---"), "");
        assert_eq!(sanitize_vocabulary_term("  PostgreSQL-  "), "PostgreSQL");
        assert_eq!(sanitize_vocabulary_term("Rust"), "Rust");
    }
}

#[cfg(test)]
mod history_row_tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn scratch_dir(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("bolo-history-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn read_history_keeps_the_last_rows_that_parse_with_file_line_ids() {
        let dir = scratch_dir("tail");
        let mut text = String::new();
        for ts in 1..=5 {
            text.push_str(&format!("{{\"ts\":{ts},\"text\":\"row {ts}\"}}\n"));
        }
        text.push_str("not json\n\n");
        text.push_str("{\"id\":\"rec_9\",\"ts\":9,\"text\":\"row 9\"}\n");
        fs::write(dir.join("history.jsonl"), text).unwrap();

        let rows = read_history_in(&dir, 3);
        let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["hist_4_3", "hist_5_4", "rec_9"]);
        assert_eq!(read_history_in(&dir, 100).len(), 6);
        // The invented ids are the ones deletion matches.
        assert!(delete_history_item_in(&dir, "hist_4_3", Some(4), None).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_poll_sends_history_only_after_it_changed() {
        let dir = scratch_dir("poll");
        let (empty_rev, rows) = history_since_in(&dir, "", 100);
        assert_eq!(rows.map(|r| r.len()), Some(0));
        assert_eq!(history_since_in(&dir, &empty_rev, 100).1, None);

        let append = |text: &str| {
            let entry = HistoryEntry {
                id: text,
                ts: 1,
                kind: "dictation",
                text,
                audio_id: None,
                duration_s: None,
                images: None,
                context: HistoryContext::from_app(None),
            };
            append_history_entry(&dir, &entry).unwrap();
        };
        append("first");
        let (rev, rows) = history_since_in(&dir, &empty_rev, 100);
        assert_eq!(rows.unwrap()[0]["text"], "first");
        // Unchanged: the page keeps what it has and nothing is parsed.
        assert_eq!(history_since_in(&dir, &rev, 100), (rev.clone(), None));

        append("second");
        let (after_append, rows) = history_since_in(&dir, &rev, 100);
        assert_eq!(rows.unwrap().len(), 2);

        assert!(delete_history_item_in(&dir, "first", None, None).unwrap());
        let (after_delete, rows) = history_since_in(&dir, &after_append, 100);
        assert_ne!(after_delete, after_append);
        assert_eq!(rows.unwrap()[0]["text"], "second");

        clear_history_in(&dir).unwrap();
        let (cleared, rows) = history_since_in(&dir, &after_delete, 100);
        assert_eq!(cleared, empty_rev);
        assert_eq!(rows.map(|r| r.len()), Some(0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_round_trips_with_old_rows_and_survives_delete() {
        let dir = scratch_dir("context");
        let path = dir.join("history.jsonl");
        let old = "{\"ts\":1,\"text\":\"old prompt\"}\n";
        fs::write(&path, old).unwrap();
        let text = "Déjà vu. Next piece.";
        let breaks = [text.find("Next").unwrap()];
        let entry = HistoryEntry {
            id: "rec_new",
            ts: 2,
            kind: "dictation",
            text,
            audio_id: Some("rec_new"),
            duration_s: Some(2.0),
            images: None,
            context: HistoryContext {
                app: Some("Example App"),
                bundle_id: Some("org.example.app"),
                piece_breaks: &breaks,
            },
        };
        append_history_entry(&dir, &entry).unwrap();
        let (rows, skipped) = read_history_rows(&path).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].bolo_id, None);
        assert_eq!(rows[0].text, "old prompt");
        assert_eq!(rows[1].text, text);
        assert!(delete_history_item_in(&dir, "hist_1_0", None, None).unwrap());
        let row: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(row["app"], "Example App");
        assert_eq!(row["bundle_id"], "org.example.app");
        assert_eq!(row["piece_breaks"], serde_json::json!(breaks));
        assert_eq!(
            row["text"].as_str().unwrap().get(breaks[0]..),
            Some("Next piece.")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn entry<'a>(id: &'a str, text: &'a str) -> HistoryEntry<'a> {
        HistoryEntry {
            id,
            ts: 1_700_000_000,
            kind: "dictation",
            text,
            audio_id: Some(id),
            duration_s: Some(1.0),
            images: None,
            context: HistoryContext::from_app(None),
        }
    }

    fn texts(dir: &Path) -> Vec<String> {
        read_history_in(dir, 100)
            .iter()
            .map(|row| row["text"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS does not apply RLIMIT_FSIZE to O_APPEND writes, so the full disk cannot be faked"
    )]
    fn a_row_cut_short_by_a_full_disk_never_hides_the_next_one() {
        const TEST: &str =
            "userdata::history_row_tests::a_row_cut_short_by_a_full_disk_never_hides_the_next_one";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = scratch_dir("full-disk");
        append_history_entry(&dir, &entry("rec_1", "Saved before the disk filled.")).unwrap();
        let before = fs::metadata(dir.join("history.jsonl")).unwrap().len();

        // Room for half of the next row only.
        full_disk::limit_file_size(Some(before + 60));
        let cut = append_history_entry(&dir, &entry("rec_2", "Spoken on a full disk."));
        full_disk::limit_file_size(None);
        assert!(cut.is_err(), "the write must fail on the full disk");

        // Space is back: the next dictation is saved and readable, and the
        // cut row goes in whole with it.
        append_history_entry(&dir, &entry("rec_3", "Spoken once space was back.")).unwrap();
        assert_eq!(
            texts(&dir),
            [
                "Saved before the disk filled.",
                "Spoken on a full disk.",
                "Spoken once space was back."
            ]
        );
        let (rows, skipped) = read_history_rows(&dir.join("history.jsonl")).unwrap();
        assert_eq!((rows.len(), skipped), (3, 0), "no half row is left behind");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A disk with `room` bytes left: writes what fits, then fails.
    struct FillsUp<'a> {
        file: &'a File,
        room: usize,
    }

    impl Write for FillsUp<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = self.file.write(&buf[..buf.len().min(self.room)])?;
            self.room -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_partly_written_row_is_taken_back() {
        let dir = scratch_dir("taken-back");
        let path = dir.join("history.jsonl");
        let first = "{\"id\":\"rec_1\",\"ts\":1,\"text\":\"one\"}\n";
        fs::write(&path, first).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        let line = b"{\"id\":\"rec_2\",\"ts\":2,\"text\":\"two\"}\n";
        let full = FillsUp {
            file: &file,
            room: 10,
        };
        let err = append_whole_line(&file, line, full).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_half_row_an_older_build_left_is_closed_before_the_next_row() {
        let dir = scratch_dir("half-row");
        let path = dir.join("history.jsonl");
        fs::write(
            &path,
            "{\"id\":\"rec_1\",\"ts\":1,\"text\":\"one\"}\n{\"id\":\"rec_2\",\"ts\":2,\"te",
        )
        .unwrap();
        append_history_entry(&dir, &entry("rec_3", "three")).unwrap();
        assert_eq!(texts(&dir), ["one", "three"]);
        let (rows, skipped) = read_history_rows(&path).unwrap();
        assert_eq!((rows.len(), skipped), (2, 1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_row_an_older_build_glued_to_a_half_row_is_still_read_and_deletable() {
        let dir = scratch_dir("glued-row");
        let path = dir.join("history.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"id\":\"rec_1\",\"ts\":1,\"text\":\"one\"}\n",
                "{\"id\":\"rec_2\",\"ts\":2,\"text\":\"cut {\\\"id\\\":\\\"x\\\"} sh",
                "{\"id\":\"rec_3\",\"ts\":3,\"text\":\"glued\"}\n",
                "{\"id\":\"rec_4\",\"ts\":4,\"text\":\"four\"}\n",
            ),
        )
        .unwrap();
        assert_eq!(texts(&dir), ["one", "glued", "four"]);
        let (rows, skipped) = read_history_rows(&path).unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r.bolo_id.clone().unwrap()).collect();
        assert_eq!(
            (ids, skipped),
            (vec!["rec_1".into(), "rec_3".into(), "rec_4".into()], 0)
        );
        assert!(history_has_id_in(&dir, "rec_3"));
        assert!(delete_history_item_in(&dir, "rec_3", Some(3), Some("glued")).unwrap());
        assert_eq!(texts(&dir), ["one", "four"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS does not apply RLIMIT_FSIZE to O_APPEND writes, so the full disk cannot be faked"
    )]
    fn a_row_a_full_disk_refused_goes_in_with_the_next_one() {
        const TEST: &str =
            "userdata::history_row_tests::a_row_a_full_disk_refused_goes_in_with_the_next_one";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = scratch_dir("refused-row");
        append_history_entry(&dir, &entry("rec_1", "Saved before the disk filled.")).unwrap();
        let before = fs::metadata(dir.join("history.jsonl")).unwrap().len();

        full_disk::limit_file_size(Some(before));
        assert!(append_history_entry(&dir, &entry("rec_2", "Spoken on a full disk.")).is_err());
        assert!(append_history_entry(&dir, &entry("rec_3", "Spoken on it again.")).is_err());
        full_disk::limit_file_size(None);
        assert_eq!(texts(&dir), ["Saved before the disk filled."]);

        // Space is back: the next write brings the refused rows along, and a
        // row written again (recovery saves rec_2) goes in once.
        append_history_entry(&dir, &entry("rec_2", "Spoken on a full disk.")).unwrap();
        append_history_entry(&dir, &entry("rec_4", "Spoken once space was back.")).unwrap();
        assert_eq!(
            texts(&dir),
            [
                "Saved before the disk filled.",
                "Spoken on it again.",
                "Spoken on a full disk.",
                "Spoken once space was back.",
            ]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_refused_row_recovery_saved_meanwhile_is_not_added_twice() {
        const TEST: &str = "userdata::history_row_tests::a_refused_row_recovery_saved_meanwhile_is_not_added_twice";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = scratch_dir("refused-then-recovered");
        full_disk::limit_file_size(Some(0));
        assert!(append_history_entry(&dir, &entry("rec_1", "Spoken on a full disk.")).is_err());
        full_disk::limit_file_size(None);
        // Another writer (an older Bolo, a hand edit) put it in meanwhile.
        let row = serde_json::to_string(&entry("rec_1", "Spoken on a full disk.")).unwrap();
        fs::write(dir.join("history.jsonl"), format!("{row}\n")).unwrap();
        append_history_entry(&dir, &entry("rec_2", "Next one.")).unwrap();
        assert_eq!(texts(&dir), ["Spoken on a full disk.", "Next one."]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS does not apply RLIMIT_FSIZE to O_APPEND writes, so the full disk cannot be faked"
    )]
    fn rows_a_full_disk_refused_go_in_on_quit_once_space_is_back() {
        const TEST: &str =
            "userdata::history_row_tests::rows_a_full_disk_refused_go_in_on_quit_once_space_is_back";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = scratch_dir("flush-on-quit");
        let path = dir.join("history.jsonl");
        append_history_entry(&dir, &entry("rec_1", "Saved before the disk filled.")).unwrap();
        let before = fs::metadata(&path).unwrap().len();

        full_disk::limit_file_size(Some(before));
        assert!(append_history_entry(&dir, &entry("rec_2", "Spoken on a full disk.")).is_err());
        assert!(append_history_entry(&dir, &entry("rec_3", "Spoken on it again.")).is_err());
        // Bolo quits while the disk is still full: both are counted as lost.
        assert!(flush_unsaved_history_in(&dir).is_err());
        assert_eq!(unsaved_history_rows_in(&dir), 2);
        full_disk::limit_file_size(None);
        assert_eq!(fs::metadata(&path).unwrap().len(), before);

        // Space is back and recovery saved rec_3 meanwhile: quitting puts in
        // the rest, once each, with no new row.
        let row = serde_json::to_string(&entry("rec_3", "Spoken on it again.")).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("{row}\n").as_bytes())
            .unwrap();
        flush_unsaved_history_in(&dir).unwrap();
        assert_eq!(unsaved_history_rows_in(&dir), 0);
        assert_eq!(
            texts(&dir),
            [
                "Saved before the disk filled.",
                "Spoken on it again.",
                "Spoken on a full disk.",
            ]
        );
        flush_unsaved_history_in(&dir).unwrap();
        assert_eq!(texts(&dir).len(), 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "macOS does not apply RLIMIT_FSIZE to O_APPEND writes, so the full disk cannot be faked"
    )]
    fn rows_waiting_on_a_full_disk_do_not_come_back_after_clearing_history() {
        const TEST: &str = "userdata::history_row_tests::rows_waiting_on_a_full_disk_do_not_come_back_after_clearing_history";
        if full_disk::ran_in_child(TEST) {
            return;
        }
        let dir = scratch_dir("clear-waiting");
        let recording = save_recording_wav_in(&dir.join("recordings"), "rec_2", b"RIFF").unwrap();
        append_history_entry(&dir, &entry("rec_1", "Saved before the disk filled.")).unwrap();
        let before = fs::metadata(dir.join("history.jsonl")).unwrap().len();

        full_disk::limit_file_size(Some(before));
        assert!(append_history_entry(&dir, &entry("rec_2", "Spoken on a full disk.")).is_err());
        clear_history_in(&dir).unwrap();
        full_disk::limit_file_size(None);

        assert_eq!(unsaved_history_rows_in(&dir), 0);
        flush_unsaved_history_in(&dir).unwrap();
        assert!(texts(&dir).is_empty());
        append_history_entry(&dir, &entry("rec_3", "Spoken after clearing.")).unwrap();
        assert_eq!(texts(&dir), ["Spoken after clearing."]);
        assert_eq!(fs::read(&recording).unwrap(), b"RIFF");
        fs::remove_dir_all(dir).unwrap();
    }

    /// History as an older build left it: a row whose write stopped inside a
    /// character of Hindi text, with the next row glued on.
    fn history_cut_inside_a_character() -> Vec<u8> {
        let first = serde_json::to_vec(&entry("rec_1", "पहला वाक्य")).unwrap();
        let cut = serde_json::to_vec(&entry("rec_2", "दूसरा वाक्य")).unwrap();
        let at = cut.windows(3).position(|c| c == "द".as_bytes()).unwrap() + 1;
        let glued = serde_json::to_vec(&entry("rec_3", "तीसरा वाक्य")).unwrap();
        [&first[..], b"\n", &cut[..at], &glued[..], b"\n"].concat()
    }

    #[test]
    fn a_row_cut_inside_a_character_never_hides_the_history() {
        let dir = scratch_dir("cut-character");
        fs::write(dir.join("history.jsonl"), history_cut_inside_a_character()).unwrap();
        append_history_entry(&dir, &entry("rec_4", "चौथा वाक्य")).unwrap();
        assert_eq!(texts(&dir), ["पहला वाक्य", "तीसरा वाक्य", "चौथा वाक्य"]);
        assert!(delete_history_item_in(&dir, "rec_3", None, Some("तीसरा वाक्य")).unwrap());
        assert_eq!(texts(&dir), ["पहला वाक्य", "चौथा वाक्य"]);
        assert!(delete_history_item_in(&dir, "rec_4", None, None).unwrap());
        assert_eq!(texts(&dir), ["पहला वाक्य"]);
        fs::remove_dir_all(dir).unwrap();
    }

    fn history_has_id_in(dir: &Path, id: &str) -> bool {
        let (rows, _) = read_history_rows(&dir.join("history.jsonl")).unwrap();
        rows.iter().any(|row| row.bolo_id.as_deref() == Some(id))
    }

    const CRASH_WORKER_DIR: &str = "BOLO_TEST_HISTORY_CRASH_DIR";
    const CRASH_KEEP: &str = r#"{"id":"keep","ts":2,"text":"the surviving prompt"}"#;

    #[test]
    fn kill_between_history_stage_and_rename_keeps_the_old_file() {
        // Run the staging operation in a process the parent can actually kill.
        if let Some(dir) = std::env::var_os(CRASH_WORKER_DIR) {
            let dir = Path::new(&dir);
            let _lock = lock_history(dir).unwrap();
            stage_history_replacement(dir, &[CRASH_KEEP]).unwrap();
            fs::write(dir.join("ready"), []).unwrap();
            loop {
                std::thread::park();
            }
        }

        let dir = scratch_dir("crash");
        let path = dir.join("history.jsonl");
        let original =
            format!("{{\"id\":\"drop\",\"ts\":1,\"text\":\"delete me\"}}\n{CRASH_KEEP}\n");
        fs::write(&path, &original).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "userdata::history_row_tests::kill_between_history_stage_and_rename_keeps_the_old_file"])
            .env(CRASH_WORKER_DIR, &dir)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let ready = dir.join("ready");
        while !ready.exists() && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        assert!(!child.wait().unwrap().success());
        assert!(
            ready.exists(),
            "child never finished writing the replacement"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            fs::read_to_string(dir.join("history.jsonl.tmp")).unwrap(),
            format!("{CRASH_KEEP}\n")
        );

        assert!(delete_history_item_in(&dir, "drop", None, None).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{CRASH_KEEP}\n")
        );
        assert!(!dir.join("history.jsonl.tmp").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Synthetic fixtures only: a scratch dir with three rows (two share an id)
    /// and a WAV for each audio id.
    fn seed_history_with_recordings(label: &str) -> PathBuf {
        let dir = scratch_dir(label);
        fs::create_dir(dir.join("recordings")).unwrap();
        for id in ["rec_1", "rec_2", "rec_3"] {
            fs::write(dir.join("recordings").join(format!("{id}.wav")), id).unwrap();
        }
        fs::write(
            dir.join("history.jsonl"),
            concat!(
                r#"{"id":"rec_1","ts":1,"text":"one","audio_id":"rec_1"}"#,
                "\n",
                r#"{"id":"rec_2","ts":2,"text":"two","audio_id":"rec_2"}"#,
                "\n",
                r#"{"id":"rec_2","ts":3,"kind":"enhanced","text":"two again"}"#,
                "\n",
                r#"{"id":"rec_3","ts":4,"text":"three","audio_id":"rec_3"}"#,
                "\n",
            ),
        )
        .unwrap();
        dir
    }

    fn recordings_left(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.join("recordings"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn texts_left(dir: &Path) -> Vec<String> {
        let (rows, _) = read_history_rows(&dir.join("history.jsonl")).unwrap();
        rows.into_iter().map(|r| r.text).collect()
    }

    #[test]
    fn deleting_the_newer_of_two_rows_sharing_an_id_keeps_the_older() {
        let dir = seed_history_with_recordings("delete-newer");
        assert!(delete_history_item_in(&dir, "rec_2", Some(3), Some("two again")).unwrap());
        assert_eq!(texts_left(&dir), ["one", "two", "three"]);
        assert_eq!(
            recordings_left(&dir),
            ["rec_1.wav", "rec_2.wav", "rec_3.wav"],
            "a recording was deleted with its history row"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleting_the_older_of_two_rows_sharing_an_id_keeps_the_newer() {
        let dir = seed_history_with_recordings("delete-older");
        assert!(delete_history_item_in(&dir, "rec_2", Some(2), Some("two")).unwrap());
        assert_eq!(texts_left(&dir), ["one", "two again", "three"]);
        assert!(!delete_history_item_in(&dir, "rec_2", Some(2), Some("two")).unwrap());
        assert_eq!(texts_left(&dir), ["one", "two again", "three"]);
        assert_eq!(
            recordings_left(&dir),
            ["rec_1.wav", "rec_2.wav", "rec_3.wav"],
            "a recording was deleted with its history row"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_id_only_delete_removes_only_the_newest_row_with_that_id() {
        let dir = seed_history_with_recordings("delete-id-only");
        assert!(delete_history_item_in(&dir, "rec_2", None, None).unwrap());
        assert_eq!(texts_left(&dir), ["one", "two", "three"]);
        assert!(delete_history_item_in(&dir, "rec_2", None, None).unwrap());
        assert_eq!(texts_left(&dir), ["one", "three"]);
        assert!(!delete_history_item_in(&dir, "rec_2", None, None).unwrap());
        assert_eq!(
            recordings_left(&dir),
            ["rec_1.wav", "rec_2.wav", "rec_3.wav"],
            "a recording was deleted with its history row"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_delete_with_a_mismatched_ts_or_text_removes_nothing() {
        let dir = seed_history_with_recordings("delete-mismatch");
        assert!(!delete_history_item_in(&dir, "rec_2", Some(4), None).unwrap());
        assert!(!delete_history_item_in(&dir, "rec_2", Some(2), Some("two again")).unwrap());
        assert_eq!(texts_left(&dir), ["one", "two", "two again", "three"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleting_a_visible_card_never_removes_an_older_row_outside_the_window() {
        let dir = scratch_dir("delete-window");
        let mut content = String::from(r#"{"id":"dup","ts":1,"text":"hidden"}"#);
        content.push('\n');
        for n in 0..99 {
            content.push_str(&format!(
                r#"{{"id":"fill_{n}","ts":{},"text":"filler {n}"}}"#,
                n + 2
            ));
            content.push('\n');
        }
        content.push_str(r#"{"id":"dup","ts":200,"text":"clicked"}"#);
        content.push('\n');
        fs::write(dir.join("history.jsonl"), &content).unwrap();

        let (rows, _) = parse_history_rows(&content);
        let visible = &rows[rows.len() - 100..];
        assert!(visible.iter().all(|r| r.text != "hidden"));
        let card = visible.iter().find(|r| r.text == "clicked").unwrap();

        assert!(delete_history_item_in(&dir, "dup", Some(card.ts), Some(&card.text)).unwrap());
        let left = texts_left(&dir);
        assert_eq!(left.len(), 100);
        assert_eq!(left[0], "hidden");
        assert!(!left.iter().any(|t| t == "clicked"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clearing_history_removes_only_the_rows_and_keeps_the_recordings() {
        let dir = seed_history_with_recordings("keep-on-clear");
        fs::write(dir.join("history.jsonl.tmp"), "stale").unwrap();
        clear_history_in(&dir).unwrap();
        assert!(!dir.join("history.jsonl").exists());
        assert!(!dir.join("history.jsonl.tmp").exists());
        assert_eq!(
            recordings_left(&dir),
            ["rec_1.wav", "rec_2.wav", "rec_3.wav"],
            "clearing history deleted recordings"
        );
        // Clearing an already empty history is fine too.
        clear_history_in(&dir).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn typed_rows_read_every_field_and_never_invent_ids() {
        let content = concat!(
            r#"{"id":"rec_1","ts":100,"kind":"dictation","text":"hello there","audio_id":"rec_1","duration_s":2.5,"images":["/a.png","/b.png"]}"#,
            "\n",
            r#"{"ts":200,"kind":"enhanced","text":"no id on this one","images":null}"#,
            "\n",
            r#"{"id":null,"ts":300,"text":"null id, no kind"}"#,
            "\n",
        );
        let (rows, skipped) = parse_history_rows(content);
        assert_eq!(skipped, 0);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].bolo_id.as_deref(), Some("rec_1"));
        assert_eq!(rows[0].ts, 100);
        assert_eq!(rows[0].kind, HistoryKind::Dictation);
        assert_eq!(rows[0].duration_s, Some(2.5));
        assert_eq!(rows[0].image_count, 2);
        assert_eq!(rows[1].bolo_id, None);
        assert_eq!(rows[1].kind, HistoryKind::Enhanced);
        assert_eq!(rows[1].image_count, 0);
        assert_eq!(rows[2].bolo_id, None);
        assert_eq!(rows[2].kind, HistoryKind::Dictation);
        assert_eq!(rows[2].line, 2);
    }

    #[test]
    fn unusable_lines_are_counted_and_blank_lines_are_not() {
        let content = concat!(
            "\n",
            r#"{"ts":1,"text":"fine"}"#,
            "\n",
            "{not json at all\n",
            r#"{"text":"no ts"}"#,
            "\n",
            r#"{"ts":5}"#,
            "\n",
            r#"{"ts":6,"text":"   "}"#,
            "\n",
            r#"{"ts":7,"text":"half written"#, // truncated last line, no newline
        );
        let (rows, skipped) = parse_history_rows(content);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "fine");
        assert_eq!(rows[0].line, 1);
        assert_eq!(skipped, 5);
    }

    #[test]
    fn unknown_kinds_survive_and_a_missing_file_is_an_error() {
        let (rows, _) = parse_history_rows(r#"{"ts":1,"kind":"imported","text":"x"}"#);
        assert_eq!(rows[0].kind, HistoryKind::Other("imported".into()));
        assert_eq!(rows[0].kind.as_str(), "imported");
        let missing = std::env::temp_dir().join("bolo-no-such-history-file.jsonl");
        let err = read_history_rows(&missing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
