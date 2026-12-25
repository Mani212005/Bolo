pub mod fasterwhisper;
pub mod groq;
pub mod parakeet;
pub mod whisper;

use crate::config::{Config, SttBackend};
use std::sync::Arc;
use std::time::Duration;

#[async_trait::async_trait]
pub trait SttProvider: Send + Sync {
    /// Takes 16kHz mono i16 PCM as a WAV byte blob, returns transcript text.
    /// Borrowed, so a retry never needs a second copy of a long recording.
    async fn transcribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript>;

    /// The one retry after `transcribe` came back without words. A backend
    /// whose decoder can collapse decodes differently here; the default asks
    /// again.
    async fn retranscribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        self.transcribe(wav_bytes).await
    }

    /// Listens again if words that were said may be missing from `heard`, and
    /// returns the fuller transcript. A backend that cannot tell keeps `heard`.
    async fn find_lost_words(
        &self,
        _wav_bytes: &[u8],
        heard: Option<Transcript>,
    ) -> Option<Transcript> {
        heard
    }

    /// The engine that hears a recording while it is spoken and gets the first
    /// try, if this is that backend.
    fn parakeet(&self) -> Option<&parakeet::Parakeet> {
        None
    }

    /// Gets the model ready for the next transcription: loads it if it was
    /// let go, and allocates its decode state. Called on its own thread when
    /// a dictation starts, so the work happens while the user speaks; a no-op
    /// when the model is warm.
    fn warmup(&self) {}

    /// Lets the model go to free its memory if it went unused for `idle`.
    /// The next `warmup` or transcription loads it again. Backends without a
    /// local model keep nothing to let go.
    fn unload_if_idle(&self, _idle: Duration) {}
}

pub struct Transcript {
    pub text: String,
    pub raw_json: String,
    #[allow(dead_code)]
    pub latency_ms: u128,
    /// The decoder skipped a stretch of audio: part of the recording came back
    /// as punctuation only, so its words are missing from `text`.
    pub skipped_audio: bool,
    /// More was said than is in `text`, as far as the backend can tell.
    pub may_lack_words: bool,
}

impl Transcript {
    /// Every stretch of the audio came back as words.
    fn complete(&self) -> bool {
        has_words(&self.text) && !self.skipped_audio
    }
}

/// Whether `text` is a transcription at all: it has a letter or a digit, not
/// only punctuation and whitespace such as a lone ",".
pub fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// Whether `text` only says what kind of sound there was, as Whisper does for
/// noise: "[Music]" or "(knocking)". Words beside such a note make it speech.
pub fn is_only_notes(text: &str) -> bool {
    let mut closing = None;
    let mut notes = false;
    for c in text.chars() {
        match (closing, c) {
            (None, '[') => closing = Some(']'),
            (None, '(') => closing = Some(')'),
            (None, _) if c.is_alphanumeric() => return false,
            (Some(end), _) if c == end => {
                closing = None;
                notes = true;
            }
            _ => {}
        }
    }
    notes && closing.is_none()
}

/// Transcribes speech, retrying once when the result has no words or skipped
/// part of the audio, and looks for words that are still missing. `None` means
/// that no words were heard: the caller says so instead of pasting a stray ",".
pub async fn transcribe_speech(
    stt: &dyn SttProvider,
    wav_bytes: impl AsRef<[u8]>,
) -> anyhow::Result<Option<Transcript>> {
    let wav_bytes = wav_bytes.as_ref();
    if let Some(parakeet) = stt.parakeet() {
        if let Some(transcript) = parakeet.transcribe(wav_bytes).await {
            return Ok(Some(transcript));
        }
    }
    listen(stt, wav_bytes).await
}

/// [`transcribe_speech`] for a dictation that Parakeet may have `heard` while
/// it was spoken.
pub async fn transcribe_dictation(
    stt: &dyn SttProvider,
    heard: Option<parakeet::Heard>,
    wav_bytes: &[u8],
) -> anyhow::Result<Option<Transcript>> {
    let Some(heard) = heard else {
        return transcribe_speech(stt, wav_bytes).await;
    };
    match heard.transcript().await {
        Some(transcript) => Ok(Some(transcript)),
        None => listen(stt, wav_bytes).await,
    }
}

async fn listen(stt: &dyn SttProvider, wav_bytes: &[u8]) -> anyhow::Result<Option<Transcript>> {
    let first = stt.transcribe(wav_bytes).await?;
    let heard = if first.complete() {
        Some(first)
    } else {
        retry(stt, wav_bytes, first).await
    };
    Ok(stt.find_lost_words(wav_bytes, heard).await)
}

async fn retry(stt: &dyn SttProvider, wav_bytes: &[u8], first: Transcript) -> Option<Transcript> {
    eprintln!("[stt]     {}", retry_note(&first));
    let second = match stt.retranscribe(wav_bytes).await {
        Ok(t) => Some(t),
        Err(e) => {
            eprintln!("[stt]     retry failed: {e:#}");
            None
        }
    };
    let chosen = pick_retry(first, second);
    match &chosen {
        Some(t) => eprintln!("[stt]     retry kept {} chars", t.text.chars().count()),
        None => eprintln!("[stt]     retry heard no words either"),
    }
    chosen
}

/// Why a transcript is retried, as counts only: the daemon log is a file on
/// disk, so it never gets the words someone dictated.
fn retry_note(first: &Transcript) -> String {
    format!(
        "incomplete transcript: {} chars, {} words, skipped_audio={}; retrying once",
        first.text.chars().count(),
        first.text.split_whitespace().count(),
        first.skipped_audio
    )
}

/// After a retry, the most complete transcript with words: a full retry
/// beats a partial first try, which beats a partial retry.
fn pick_retry(first: Transcript, second: Option<Transcript>) -> Option<Transcript> {
    match second {
        Some(second) if second.complete() => Some(second),
        _ if has_words(&first.text) => Some(first),
        Some(second) if has_words(&second.text) => Some(second),
        _ => None,
    }
}

/// Build the configured STT backend. Groq needs GROQ_API_KEY; the local
/// whisper backend needs no key and no network (after the one-time model
/// download).
pub fn make_provider(cfg: &Config) -> anyhow::Result<Arc<dyn SttProvider>> {
    crate::userdata::ensure_starter_files();
    match cfg.stt.provider {
        SttBackend::Groq => Ok(Arc::new(groq::GroqStt::new(cfg.groq.clone())?)),
        SttBackend::Whisper => Ok(Arc::new(whisper::WhisperStt::new(
            &cfg.stt.whisper,
            &cfg.groq.language,
        )?)),
        SttBackend::Parakeet => {
            // Loads while Whisper does.
            let parakeet = parakeet::Parakeet::start();
            let whisper = whisper::WhisperStt::new(&cfg.stt.whisper, &cfg.groq.language)?;
            Ok(Arc::new(parakeet::ParakeetStt {
                parakeet,
                whisper: Arc::new(whisper),
            }))
        }
        // Shares the [stt.whisper] model knob: one "local model" setting.
        SttBackend::FasterWhisper => Ok(Arc::new(fasterwhisper::FasterWhisperStt::new(
            &cfg.stt.whisper.model,
        )?)),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    pub fn transcript(text: &str) -> Transcript {
        Transcript {
            text: text.to_string(),
            raw_json: "{}".to_string(),
            latency_ms: 0,
            skipped_audio: false,
            may_lack_words: false,
        }
    }

    /// Answers each call with the next scripted transcript and records which
    /// method was called.
    pub struct ScriptedStt {
        answers: Mutex<Vec<Transcript>>,
        pub calls: Mutex<Vec<&'static str>>,
    }

    impl ScriptedStt {
        pub fn new(answers: Vec<Transcript>) -> Self {
            Self {
                answers: Mutex::new(answers),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn answer(&self, call: &'static str) -> anyhow::Result<Transcript> {
            self.calls.lock().unwrap().push(call);
            let mut answers = self.answers.lock().unwrap();
            anyhow::ensure!(!answers.is_empty(), "unexpected {call}");
            Ok(answers.remove(0))
        }
    }

    #[async_trait::async_trait]
    impl SttProvider for ScriptedStt {
        async fn transcribe(&self, _wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            self.answer("transcribe")
        }
        async fn retranscribe(&self, _wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            self.answer("retranscribe")
        }
    }

    fn heard(answers: Vec<Transcript>) -> (Option<String>, Vec<&'static str>) {
        let stt = ScriptedStt::new(answers);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let heard = runtime
            .block_on(transcribe_speech(&stt, Vec::<u8>::new()))
            .unwrap()
            .map(|t| t.text);
        let calls = stt.calls.lock().unwrap().clone();
        (heard, calls)
    }

    #[test]
    fn words_are_letters_or_digits() {
        assert!(has_words("Hello."));
        assert!(has_words("42"));
        assert!(has_words("- Okay"));
        assert!(!has_words(","));
        assert!(!has_words(""));
        assert!(!has_words(" , . - ... \n"));
        assert!(!has_words("- -"));
    }

    #[test]
    fn a_note_about_a_sound_is_not_speech() {
        for note in [
            "[Music]",
            "(knocking)",
            " [ Silence ] ",
            "[Music] (door closes).",
        ] {
            assert!(is_only_notes(note), "{note}");
        }
        for speech in [
            "[Silence] Send it.",
            "Send it. (laughs)",
            "Send it.",
            "Press [Enter] twice",
            "(unfinished",
            "",
            ",",
        ] {
            assert!(!is_only_notes(speech), "{speech}");
        }
    }

    #[test]
    fn a_normal_transcript_is_kept_without_a_retry() {
        assert_eq!(
            heard(vec![transcript("Ship it, please.")]),
            (Some("Ship it, please.".to_string()), vec!["transcribe"])
        );
    }

    #[test]
    fn a_lone_comma_is_retried_once() {
        assert_eq!(
            heard(vec![
                transcript(","),
                transcript("You can use Claude for it.")
            ]),
            (
                Some("You can use Claude for it.".to_string()),
                vec!["transcribe", "retranscribe"]
            )
        );
    }

    #[test]
    fn punctuation_and_spaces_twice_is_not_caught() {
        assert_eq!(
            heard(vec![transcript(" , . - "), transcript("- -")]),
            (None, vec!["transcribe", "retranscribe"])
        );
        assert_eq!(
            heard(vec![transcript(","), transcript(",")]),
            (None, vec!["transcribe", "retranscribe"])
        );
    }

    #[test]
    fn skipped_audio_is_retried_and_the_full_retry_wins() {
        let partial = Transcript {
            skipped_audio: true,
            ..transcript("the last few words")
        };
        assert_eq!(
            heard(vec![partial, transcript("All of it. The last few words")]),
            (
                Some("All of it. The last few words".to_string()),
                vec!["transcribe", "retranscribe"]
            )
        );
    }

    #[test]
    fn a_partial_first_try_beats_a_retry_without_words() {
        let partial = Transcript {
            skipped_audio: true,
            ..transcript("the last few words")
        };
        assert_eq!(
            heard(vec![partial, transcript(",")]),
            (
                Some("the last few words".to_string()),
                vec!["transcribe", "retranscribe"]
            )
        );
    }

    #[test]
    fn the_retry_note_counts_and_never_quotes_the_words() {
        let partial = Transcript {
            skipped_audio: true,
            ..transcript("send the budget memo")
        };
        let note = retry_note(&partial);
        assert_eq!(
            note,
            "incomplete transcript: 20 chars, 4 words, skipped_audio=true; retrying once"
        );
        for word in ["send", "budget", "memo"] {
            assert!(!note.contains(word), "{note:?} quotes {word:?}");
        }
    }

    #[test]
    fn a_failed_retry_falls_back_to_not_caught() {
        // The retry errors (no scripted answer left): still no paste.
        assert_eq!(
            heard(vec![transcript(",")]),
            (None, vec!["transcribe", "retranscribe"])
        );
    }
}
