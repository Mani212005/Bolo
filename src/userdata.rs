//! User-editable data files under ~/.config/bolo — the "settings box" until
//! a real UI exists. Read fresh on every use so edits apply without a
//! daemon restart.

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

pub fn create_private_session_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

pub fn save_recording_wav(id: &str, wav_bytes: &[u8]) -> std::io::Result<PathBuf> {
    let dir = recordings_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.wav"));
    std::fs::write(&path, wav_bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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

pub fn append_history(
    kind: &str,
    text: &str,
    audio_id: Option<&str>,
    duration_s: Option<f64>,
    images: Option<&[PathBuf]>,
) {
    let _ = std::fs::create_dir_all(data_dir());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let id = audio_id
        .map(String::from)
        .unwrap_or_else(|| format!("rec_{now_ms}"));
    let img_list: Option<Vec<String>> = images.map(|imgs| {
        imgs.iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect()
    });
    let line = serde_json::json!({
        "id": id,
        "ts": now,
        "kind": kind,
        "text": text,
        "audio_id": audio_id,
        "duration_s": duration_s,
        "images": img_list,
    });
    use std::io::Write;
    if let Ok(mut f) = std::fs::File::options()
        .create(true)
        .append(true)
        .open(history_path())
    {
        let _ = writeln!(f, "{line}");
    }
}

pub fn read_history(max: usize) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(history_path()).unwrap_or_default();
    let all: Vec<serde_json::Value> = text
        .lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let mut val: serde_json::Value = serde_json::from_str(l).ok()?;
            if val.get("id").is_none() || val["id"].is_null() {
                let ts = val.get("ts").and_then(|t| t.as_u64()).unwrap_or(0);
                val["id"] = serde_json::json!(format!("hist_{ts}_{i}"));
            }
            Some(val)
        })
        .collect();
    let skip = all.len().saturating_sub(max);
    all.into_iter().skip(skip).collect()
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
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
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

pub fn delete_history_item(id: &str) -> bool {
    let text = std::fs::read_to_string(history_path()).unwrap_or_default();
    let mut found = false;
    let remaining: Vec<String> = text
        .lines()
        .enumerate()
        .filter_map(|(i, l)| {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(l) {
                let item_id = val
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| {
                        let ts = val.get("ts").and_then(|t| t.as_u64()).unwrap_or(0);
                        format!("hist_{ts}_{i}")
                    });
                if item_id == id {
                    found = true;
                    let audio_path = recordings_dir().join(format!("{id}.wav"));
                    let _ = std::fs::remove_file(audio_path);
                    return None;
                }
            }
            Some(l.to_string())
        })
        .collect();

    if found {
        let _ = std::fs::write(history_path(), remaining.join("\n") + "\n");
    }
    found
}

pub fn clear_history() {
    let _ = std::fs::remove_file(history_path());
    let _ = std::fs::remove_dir_all(recordings_dir());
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
