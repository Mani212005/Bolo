use crate::config::WhisperConfig;
use crate::stt::{SttProvider, Transcript};
use anyhow::Context;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

/// Local whisper.cpp backend. Audio never leaves the machine.
pub struct WhisperStt {
    engine: Arc<Mutex<Engine>>,
    model: String,
    language: String,
    threads: i32,
    /// How long the encoder took for one window, in the last listen.
    encoder_time: Arc<Mutex<Duration>>,
}

/// The loaded model and its decode state. Both stay in memory between
/// dictations and are let go together after the model sits unused.
struct Engine {
    path: PathBuf,
    model: String,
    ctx: Option<WhisperContext>,
    /// Reused across utterances so we do not allocate/free ~240 MB of KV and
    /// compute buffers on every dictation.
    state: Option<WhisperState>,
    /// When the model was last loaded, warmed up or used.
    last_used: Instant,
}

impl Engine {
    /// The decode state, loading the model and allocating the state first
    /// when they are not in memory.
    fn ready(&mut self) -> anyhow::Result<&mut WhisperState> {
        self.last_used = Instant::now();
        if self.ctx.is_none() {
            self.ctx = Some(load_context(&self.path, &self.model)?);
        }
        if self.state.is_none() {
            let ctx = self.ctx.as_ref().expect("model just loaded");
            let t0 = Instant::now();
            let created = ctx.create_state().context("whisper create_state failed")?;
            eprintln!("[whisper] state warmed in {}ms", t0.elapsed().as_millis());
            self.state = Some(created);
        }
        Ok(self.state.as_mut().expect("state just created"))
    }

    /// Lets the model and its state go if they went unused for `idle`.
    fn unload_if_idle(&mut self, idle: Duration) -> bool {
        let unused = self.last_used.elapsed();
        if self.ctx.is_none() || unused < idle {
            return false;
        }
        self.state = None;
        self.ctx = None;
        eprintln!(
            "[whisper] model let go after {}s unused; the next dictation loads it again",
            unused.as_secs()
        );
        true
    }
}

/// Loads the ggml model at `path` into memory.
fn load_context(path: &std::path::Path, model: &str) -> anyhow::Result<WhisperContext> {
    let t0 = Instant::now();
    let mut ctx_params = WhisperContextParameters::default();
    ctx_params.flash_attn(true);
    let ctx =
        WhisperContext::new_with_params(path.to_str().context("non-utf8 model path")?, ctx_params)
            .with_context(|| format!("failed to load whisper model {}", path.display()))?;
    eprintln!(
        "[whisper] model={model} loaded in {}ms gpu={}",
        t0.elapsed().as_millis(),
        cfg!(target_os = "macos")
    );
    Ok(ctx)
}

pub fn models_dir() -> PathBuf {
    // Deliberately HOME-based, not XDG_DATA_HOME: snap-spawned shells (e.g.
    // VS Code's terminal) point XDG_DATA_HOME into ~/snap/<app>/, which would
    // scatter 1.6GB models across per-app dirs.
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/bolo/models")
}

pub fn model_path(name: &str) -> PathBuf {
    models_dir().join(format!("ggml-{name}.bin"))
}

/// Download the ggml model from ggerganov/whisper.cpp on Hugging Face if it
/// isn't on disk yet. Blocking; brings up its own runtime so it can be called
/// from sync startup paths.
pub fn ensure_model_blocking(name: &str) -> anyhow::Result<PathBuf> {
    let path = model_path(name);
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(models_dir())?;
    // Stock + quantized (-q5_0/-q8_0/-q5_1) models live in ggerganov's repo;
    // the distilled ones are published by the distil-whisper org under
    // different filenames. Locally everything is saved as ggml-<name>.bin.
    let url = match name {
        "distil-small.en" => {
            "https://huggingface.co/distil-whisper/distil-small.en/resolve/main/ggml-distil-small.en.bin"
                .to_string()
        }
        "distil-medium.en" => {
            "https://huggingface.co/distil-whisper/distil-medium.en/resolve/main/ggml-medium-32-2.en.bin"
                .to_string()
        }
        "distil-large-v3.5" => {
            "https://huggingface.co/distil-whisper/distil-large-v3.5-ggml/resolve/main/ggml-model.bin"
                .to_string()
        }
        _ => format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{name}.bin"),
    };
    eprintln!("[model] downloading {url} -> {}", path.display());
    let tmp = path.with_extension("bin.partial");
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let resp = reqwest::get(&url)
            .await?
            .error_for_status()
            .with_context(|| {
                format!("model \"{name}\" not found upstream (check [stt.whisper] model name)")
            })?;
        let total = resp.content_length().unwrap_or(0);
        let mut file = std::fs::File::create(&tmp)?;
        let mut resp = resp;
        let mut done: u64 = 0;
        let mut last_pct: u64 = 0;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk)?;
            done += chunk.len() as u64;
            if let Some(pct) = (done * 100).checked_div(total) {
                if pct >= last_pct + 5 {
                    last_pct = pct;
                    eprintln!("[model] {pct}% ({done}/{total} bytes)");
                }
            }
        }
        file.flush()?;
        anyhow::Ok(())
    })?;
    std::fs::rename(&tmp, &path)?;
    eprintln!("[model] saved {}", path.display());
    Ok(path)
}

/// Picks a thread count that avoids scheduling ggml CPU barriers onto Apple
/// Silicon efficiency cores (which slow down the whole barrier).
fn optimal_whisper_threads() -> i32 {
    #[cfg(target_os = "macos")]
    {
        let mut pcores: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        // SAFETY: sysctlbyname writes at most `size` bytes into `pcores`.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.perflevel0.physicalcpu".as_ptr(),
                (&mut pcores as *mut i32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && pcores > 0 {
            return pcores;
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8) as i32
}

/// Decodes 16-bit PCM WAV bytes into normalized `f32` samples. Fast-paths the
/// standard 44-byte PCM WAV layout Bolo produces and falls back to `hound` for
/// WAVs with extra metadata chunks.
fn wav_bytes_to_f32(wav_bytes: &[u8]) -> anyhow::Result<Vec<f32>> {
    if wav_bytes.len() >= 44
        && &wav_bytes[0..4] == b"RIFF"
        && &wav_bytes[8..12] == b"WAVE"
        && &wav_bytes[12..16] == b"fmt "
        && u32::from_le_bytes(wav_bytes[16..20].try_into().unwrap()) == 16
        && u16::from_le_bytes(wav_bytes[20..22].try_into().unwrap()) == 1
        && u16::from_le_bytes(wav_bytes[34..36].try_into().unwrap()) == 16
        && &wav_bytes[36..40] == b"data"
    {
        let data_len = u32::from_le_bytes(wav_bytes[40..44].try_into().unwrap()) as usize;
        let end = 44usize.saturating_add(data_len).min(wav_bytes.len());
        let pcm = &wav_bytes[44..end];
        let mut samples = Vec::with_capacity(pcm.len() / 2);
        const SCALE: f32 = 1.0 / 32768.0;
        for pair in pcm.as_chunks().0 {
            samples.push(i16::from_le_bytes(*pair) as f32 * SCALE);
        }
        return Ok(samples);
    }
    let reader = hound::WavReader::new(std::io::Cursor::new(wav_bytes))?;
    let samples: Vec<f32> = reader
        .into_samples::<i16>()
        .map(|s| s.map(|v| v as f32 / 32768.0))
        .collect::<Result<_, _>>()?;
    Ok(samples)
}

impl WhisperStt {
    pub fn new(cfg: &WhisperConfig, language: &str) -> anyhow::Result<Self> {
        let path = ensure_model_blocking(&cfg.model)?;
        // Loaded now, so a broken model shows at startup and the first
        // dictation does not wait for it.
        let ctx = load_context(&path, &cfg.model)?;
        let threads = optimal_whisper_threads();
        eprintln!("[whisper] threads={threads}");
        Ok(Self {
            engine: Arc::new(Mutex::new(Engine {
                path,
                model: cfg.model.clone(),
                ctx: Some(ctx),
                state: None,
                last_used: Instant::now(),
            })),
            model: cfg.model.clone(),
            language: language.to_string(),
            threads,
            encoder_time: Arc::default(),
        })
    }
}

/// How whisper.cpp decodes the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decode {
    /// With timestamp tokens: the decoder moves through long audio segment by
    /// segment. Primed by the vocabulary prompt, it sometimes writes one
    /// punctuation token and then the end-of-window timestamp, so a whole
    /// 30s window of speech comes back as a lone "," or "-".
    Timestamped,
    /// Without timestamp tokens, so the decoder cannot jump to the end of the
    /// window. Keeps the vocabulary prompt. Used for the retry.
    Plain,
    /// As `Plain`, for when words went missing: it may not settle for
    /// "(inaudible)" or draw random words, see [`Decode::is_careful`].
    CarefulPlain,
    /// With timestamp tokens but without the vocabulary prompt. The prompt is
    /// what makes the decoder stop after an opening "Okay." with a pause
    /// behind it, however much follows.
    CarefulUnprimed,
}

impl Decode {
    /// Whether this is a second listen for lost words. For text it finds
    /// unlikely, whisper.cpp draws random words until some look likely; a lone
    /// wrong word often does. A careful decode takes the likeliest words, and
    /// says nothing rather than something it does not believe.
    fn is_careful(self) -> bool {
        matches!(self, Decode::CarefulPlain | Decode::CarefulUnprimed)
    }
}

/// Below this mean log-probability of its tokens, Whisper is guessing.
const UNSURE: f32 = -1.0;
/// Above this probability of silence, unsure text is made up. Both values are
/// whisper.cpp's own.
const SILENCE: f32 = 0.6;
/// The length of audio Whisper hears at once, in its 10 ms units.
const WINDOW: i64 = 3000;
/// Nobody says more words than this in a second.
const FASTEST_SPEECH: f64 = 5.0;

/// How long the user may wait for a second listen, after a first one that took
/// `first`. Without a graphics chip a listen takes many seconds.
fn time_for_lost_words(first: Duration) -> Duration {
    (first * 3 / 10).max(Duration::from_secs(1))
}

/// Watches the time of one listen. whisper.cpp asks it whether to stop: after
/// the encoder, which it cannot interrupt, and after each token.
struct Watch {
    start: Instant,
    stop_at: Option<Instant>,
    /// How long the encoder took for the first window.
    encoder: OnceLock<Duration>,
}

impl Watch {
    fn new(stop_at: Option<Instant>) -> Self {
        Self {
            start: Instant::now(),
            stop_at,
            encoder: OnceLock::new(),
        }
    }

    fn must_stop(&self) -> bool {
        self.encoder.get_or_init(|| self.start.elapsed());
        self.is_late(Duration::ZERO)
    }

    /// Whether something that takes `more` ends too late.
    fn is_late(&self, more: Duration) -> bool {
        self.stop_at.is_some_and(|at| Instant::now() + more >= at)
    }

    /// # Safety
    /// `watch` points to a [`Watch`] that outlives the listen.
    unsafe extern "C" fn ask(watch: *mut c_void) -> bool {
        unsafe { &*watch.cast::<Watch>() }.must_stop()
    }
}

/// A stretch of text.
struct Segment {
    /// In 10 ms units.
    start: i64,
    text: String,
    tokens: i32,
    /// The sum over its tokens.
    logprob: f32,
    /// How likely its window is silence.
    no_speech: f32,
}

impl WhisperStt {
    /// Fails if it cannot end by `stop_at`.
    async fn decode(
        &self,
        wav_bytes: &[u8],
        mode: Decode,
        stop_at: Option<Instant>,
    ) -> anyhow::Result<Transcript> {
        let samples = wav_bytes_to_f32(wav_bytes)?;
        let engine = Arc::clone(&self.engine);
        let model = self.model.clone();
        let language = self.language.clone();
        let threads = self.threads;
        let encoder_time = Arc::clone(&self.encoder_time);
        // whisper.cpp inference is compute-bound and synchronous.
        tokio::task::spawn_blocking(move || {
            let audio_s = seconds(samples.len());
            let sound_s = sound_seconds(&samples);

            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            params.set_n_threads(threads);
            params.set_language(Some(&language));
            params.set_suppress_blank(true);
            params.set_no_timestamps(matches!(mode, Decode::Plain | Decode::CarefulPlain));
            if mode.is_careful() {
                params.set_suppress_nst(true);
                // Endless repetitions still get the random draw.
                params.set_logprob_thold(f32::NEG_INFINITY);
            }
            // Bias toward the user's vocabulary (names, jargon).
            let vocab =
                crate::userdata::vocabulary_prompt().filter(|_| mode != Decode::CarefulUnprimed);
            if let Some(v) = vocab.as_deref() {
                eprintln!("[whisper] vocabulary prompt: {} chars", v.chars().count());
                params.set_initial_prompt(v);
            }
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);

            let t0 = Instant::now();
            let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
            let state = guard.ready()?;
            let watch = Watch::new(stop_at);
            let windows = samples.len().div_ceil(WINDOW as usize * 160) as u32;
            let encoder = *encoder_time.lock().unwrap() * windows;
            anyhow::ensure!(!watch.is_late(encoder), "it would take too long");
            // SAFETY: `watch` lives until after `full`, the only user of it.
            unsafe {
                params.set_abort_callback(Some(Watch::ask));
                params.set_abort_callback_user_data((&raw const watch).cast_mut().cast());
            }
            let listened = state.full(params, &samples);
            if let Some(&time) = watch.encoder.get() {
                *encoder_time.lock().unwrap() = time;
            }
            if listened.is_err() && watch.is_late(Duration::ZERO) {
                anyhow::bail!("it took too long");
            }
            listened.context("whisper inference failed")?;
            let latency_ms = t0.elapsed().as_millis();

            let n = state.full_n_segments();
            let mut heard = Vec::with_capacity(n as usize);
            let mut segments = Vec::with_capacity(n as usize);
            for i in 0..n {
                let seg = state.get_segment(i).context("missing segment")?;
                let tokens = seg.n_tokens();
                let part = Segment {
                    start: seg.start_timestamp(),
                    text: seg.to_str().context("segment text not utf8")?.to_string(),
                    tokens,
                    logprob: (0..tokens)
                        .filter_map(|t| seg.get_token(t))
                        .map(|t| t.token_data().plog)
                        .sum(),
                    no_speech: seg.no_speech_probability(),
                };
                if mode.is_careful() && part.is_made_up() {
                    continue;
                }
                segments.push(serde_json::json!({
                    "t0": seg.start_timestamp(),
                    "t1": seg.end_timestamp(),
                    "text": part.text,
                }));
                heard.push(part);
            }
            guard.last_used = Instant::now();
            drop(guard);
            if mode.is_careful() && made_up(&heard) {
                heard.clear();
                segments.clear();
            }
            let skipped_audio = skips_audio(&heard);
            let may_lack_words = skipped_audio || lost_words(&heard, sound_s);
            let text: String = heard.iter().map(|s| s.text.as_str()).collect();
            let text = text.trim().to_string();

            let raw_json = serde_json::json!({
                "model": model, "decode": format!("{mode:?}"), "segments": segments, "text": text,
            })
            .to_string();
            eprintln!(
                "[whisper] model={} decode={:?} latency_ms={} audio_s={:.2} rtf={:.2}",
                model,
                mode,
                latency_ms,
                audio_s,
                latency_ms as f64 / 1000.0 / audio_s.max(0.001)
            );
            Ok(Transcript {
                text,
                raw_json,
                latency_ms,
                skipped_audio,
                may_lack_words,
            })
        })
        .await
        .context("whisper task panicked")?
    }
}

#[async_trait::async_trait]
impl SttProvider for WhisperStt {
    async fn transcribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        self.decode(wav_bytes, Decode::Timestamped, None).await
    }

    async fn retranscribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
        self.decode(wav_bytes, Decode::Plain, None).await
    }

    async fn find_lost_words(
        &self,
        wav_bytes: &[u8],
        mut heard: Option<Transcript>,
    ) -> Option<Transcript> {
        let first = heard.as_ref().map_or(0, |t| t.latency_ms) as u64;
        let stop_at = Instant::now() + time_for_lost_words(Duration::from_millis(first));
        for mode in [Decode::CarefulPlain, Decode::CarefulUnprimed] {
            if heard.as_ref().is_some_and(|t| !t.may_lack_words) {
                break;
            }
            match self.decode(wav_bytes, mode, Some(stop_at)).await {
                Ok(again) => {
                    let before = heard.as_ref().map_or("", |t| &t.text);
                    let fuller = wav_bytes_to_f32(wav_bytes).is_ok_and(|samples| {
                        let (all, sound) = (seconds(samples.len()), sound_seconds(&samples));
                        is_fuller(&again.text, before, all, sound)
                    });
                    // Counts only: the log is a file on disk.
                    eprintln!(
                        "[whisper] listened again for lost words: {} words, now {}, kept={fuller}",
                        words(before).len(),
                        words(&again.text).len(),
                    );
                    if fuller {
                        heard = Some(again);
                    }
                }
                Err(e) => eprintln!("[whisper] listening again failed: {e:#}"),
            }
        }
        heard
    }

    fn warmup(&self) {
        let mut engine = self.engine.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = engine.ready() {
            eprintln!("[whisper] background warmup failed: {e:#}");
        }
    }

    fn unload_if_idle(&self, idle: Duration) {
        self.engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unload_if_idle(idle);
    }
}

/// Whether a segment came back as punctuation only, such as the lone "," that
/// stands in for a whole window of speech. Whisper writes no segment at all
/// for silence, so such a segment means words went missing.
fn skips_audio(segments: &[Segment]) -> bool {
    segments.iter().any(|s| !crate::stt::has_words(&s.text))
}

impl Segment {
    fn is_made_up(&self) -> bool {
        self.no_speech > SILENCE && self.logprob < UNSURE * self.tokens as f32
    }
}

/// Whether a careful decode heard nothing. It writes a sentence for any noise,
/// but does not believe in it.
fn made_up(segments: &[Segment]) -> bool {
    let tokens: i32 = segments.iter().map(|s| s.tokens).sum();
    let logprob: f32 = segments.iter().map(|s| s.logprob).sum();
    logprob < UNSURE * tokens as f32 || segments.iter().all(|s| s.no_speech > SILENCE)
}

/// Whether words may be missing of what was said in `sound_s` seconds of
/// sound: Whisper was unsure of a window, or wrote less than a word a second.
/// People say two or three.
fn lost_words(segments: &[Segment], sound_s: f64) -> bool {
    let mut windows = std::collections::BTreeMap::<i64, (i32, f32)>::new();
    for s in segments {
        let (tokens, logprob) = windows.entry(s.start / WINDOW).or_default();
        *tokens += s.tokens;
        *logprob += s.logprob;
    }
    let unsure = windows
        .values()
        .any(|&(tokens, logprob)| logprob < UNSURE * tokens as f32);
    let words: usize = segments.iter().map(|s| words(&s.text).len()).sum();
    // Spaces do not separate the words of every language.
    let countable = segments.iter().all(|s| !s.text.chars().any(is_unspaced));
    unsure || (countable && sound_s > 2.0 && (words as f64) < sound_s)
}

fn seconds(samples: usize) -> f64 {
    samples as f64 / crate::config::PIPELINE_SAMPLE_RATE as f64
}

/// For how many seconds something stands out from the quiet of the recording,
/// short gaps included. A quiet start and the pauses between words do not
/// count, so a "yes" after a long silence is a whole answer. Steady noise has
/// nothing quiet and counts in full.
fn sound_seconds(samples: &[f32]) -> f64 {
    /// 20 ms.
    const FRAME: usize = 320;
    /// Of 0.3 s, as between the words of a sentence.
    const GAP: usize = 15;
    let loud: Vec<f32> = samples
        .as_chunks::<FRAME>()
        .0
        .iter()
        .map(|frame| (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt())
        .collect();
    let mut sorted = loud.clone();
    sorted.sort_by(f32::total_cmp);
    let n = sorted.len();
    let Some(quiet) = sorted.get(n / 10) else {
        return 0.0;
    };
    let top = &sorted[n - (n / 50).max(5).min(n)..];
    let top = top.iter().sum::<f32>() / top.len() as f32;
    let limit = quiet + 0.15 * (top - quiet);
    let (mut sound, mut gap) = (0, GAP + 1);
    for frame in loud {
        if frame > limit {
            sound += 1 + if gap <= GAP { gap } else { 0 };
            gap = 0;
        } else {
            gap += 1;
        }
    }
    seconds(sound * FRAME)
}

/// Thai to Burmese, Khmer, Japanese and Chinese letters.
fn is_unspaced(c: char) -> bool {
    matches!(c, '\u{0e00}'..='\u{109f}' | '\u{1780}'..='\u{17ff}' | '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}')
}

/// Whether `again` has words that `before` lost. More words are not enough:
/// a decoder that goes wrong also repeats itself, or writes more words than
/// fit in the recording. And where the first listen heard no words at all,
/// "Thank you." for eight seconds of hiss is not what was said, but "Do it."
/// for a short sound after a long silence is.
fn is_fuller(again: &str, before: &str, audio_s: f64, sound_s: f64) -> bool {
    let again = words(again);
    let before = if is_note(before) {
        Vec::new()
    } else {
        words(before)
    };
    let (repeated, repeated_before) = (repeats(&again), repeats(&before));
    let said = again.len() as f64;
    again.len() - repeated > before.len() - repeated_before
        && repeated <= repeated_before
        && said <= FASTEST_SPEECH * audio_s + 2.0
        && (!before.is_empty() || said >= sound_s)
}

/// Whether `text` only says what kind of sound there was: "[Silence]".
fn is_note(text: &str) -> bool {
    let text = text.trim();
    text.starts_with(['[', '(']) && text.ends_with([']', ')'])
}

/// The words of `text`, without capitals and punctuation.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split_whitespace()
        .map(|word| word.chars().filter(|c| c.is_alphanumeric()).collect())
        .filter(|word: &String| !word.is_empty())
        .collect()
}

/// How many of `words` only repeat the ones right before them, up to eight
/// at a time.
fn repeats(words: &[String]) -> usize {
    let (mut repeated, mut at) = (0, 0);
    while at < words.len() {
        let same = (1..=8.min(at).min(words.len() - at))
            .rev()
            .find(|&n| words[at - n..at] == words[at..at + n]);
        repeated += same.unwrap_or(0);
        at += same.unwrap_or(1);
    }
    repeated
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segments of 5 s that Whisper is sure of.
    fn segs(texts: &[&str]) -> Vec<Segment> {
        (0..)
            .zip(texts)
            .map(|(i, text)| Segment {
                start: i * 500,
                text: text.to_string(),
                tokens: 10,
                logprob: -3.0,
                no_speech: 0.0,
            })
            .collect()
    }

    #[test]
    fn a_second_listen_has_a_time_limit() {
        let ms = Duration::from_millis;
        assert_eq!(time_for_lost_words(ms(0)), ms(1000));
        assert_eq!(time_for_lost_words(ms(500)), ms(1000));
        assert_eq!(time_for_lost_words(ms(10_000)), ms(3000));

        let late = Watch::new(Some(Instant::now()));
        let asked = (&raw const late).cast_mut().cast();
        assert!(unsafe { Watch::ask(asked) });
        let soon = Watch::new(Some(Instant::now() + ms(60_000)));
        assert!(!soon.must_stop() && !soon.is_late(ms(30_000)));
        // An encoder that takes this long is not even started.
        assert!(soon.is_late(ms(60_000)));
        // The first listen takes as long as it needs.
        assert!(!Watch::new(None).must_stop());
        assert!(soon.encoder.get().unwrap() < &ms(10_000));
    }

    #[test]
    fn a_sentence_for_noise_is_made_up() {
        assert!(!made_up(&segs(&[" Remind me to call the bank."])));
        let mut noise = segs(&[" I'm not sure what to do with this."]);
        noise[0].logprob = -15.9;
        assert!(made_up(&noise));
        let mut silence = segs(&[" Thank you."]);
        silence[0].no_speech = 0.9;
        assert!(made_up(&silence));
    }

    #[test]
    fn unlikely_or_very_short_text_lost_words() {
        let full = " a sentence with as many words as were said";
        assert!(!lost_words(&segs(&[full]), 5.0));
        assert!(!lost_words(&segs(&[" Okay."]), 2.0));
        // Whisper can be sure of the only word it wrote.
        assert!(lost_words(&segs(&[" Okay."]), 14.0));
        assert!(lost_words(&[], 14.0));
        let mut guess = segs(&[" It is a hill."]);
        guess[0].logprob = -13.7;
        assert!(lost_words(&guess, 3.0));
        // One bad window in a long dictation is enough.
        let mut long = segs(&[full; 12]);
        assert!(!lost_words(&long, 60.0));
        for s in &mut long[6..] {
            s.logprob = -14.0;
        }
        assert!(lost_words(&long, 60.0));
    }

    #[test]
    fn a_text_with_more_words_is_only_fuller_if_they_were_said() {
        let fuller = |again, before, sound_s| is_fuller(again, before, 9.0, sound_s);
        assert!(fuller("Yeah. No, keep the old colour.", "Yeah.", 3.0));
        assert!(fuller("Remind me to call.", "", 2.0));
        assert!(!fuller("Yeah.", "Yeah.", 3.0));
        assert!(!fuller("", "", 3.0));
        assert!(!fuller(
            "Keep the colour.",
            "Yes, keep the old colour.",
            3.0
        ));
        // Longer only because it repeats itself.
        assert!(!fuller(
            "I think so. I think so. I think so.",
            "I think so.",
            9.0
        ));
        assert!(!fuller("Yes, do it. Do it. Do it.", "Yes, do.", 9.0));
        // Someone who did say a thing twice keeps it.
        assert!(fuller("No, no, keep the old colour.", "No, no.", 3.0));
        // Whisper writes this for noise, but it can also have been said.
        assert!(!fuller("Thank you.", "[Silence]", 8.0));
        assert!(!fuller("Thank you.", "", 8.0));
        assert!(fuller("Do it.", "[BLANK_AUDIO]", 0.3));
        assert!(fuller("Keep it.", "(speaking in foreign language)", 1.5));
        // Twelve words in a second.
        assert!(!is_fuller("a b c d e f g h i j k l", "a", 1.0, 1.0));
    }

    #[test]
    fn only_what_stands_out_from_the_quiet_is_sound() {
        // Seconds of sound (true) and of quiet (false), with a little noise.
        let recording = |parts: &[(bool, f64)]| -> Vec<f32> {
            let mut samples = Vec::new();
            for &(sound, seconds) in parts {
                for i in 0..(seconds * 16_000.0) as usize {
                    let noise = ((i * 7919) % 101) as f32 / 101.0 - 0.5;
                    let tone = if sound { (i as f32 * 0.07).sin() } else { 0.0 };
                    samples.push(0.002 * noise + 0.1 * tone);
                }
            }
            samples
        };
        let near = |parts: &[(bool, f64)], seconds: f64| {
            let sound = sound_seconds(&recording(parts));
            assert!((sound - seconds).abs() < 0.1, "{sound} for {parts:?}");
        };
        // "Yes." after a long quiet start.
        near(&[(false, 7.0), (true, 0.4), (false, 1.0)], 0.4);
        // Slow speech: the pauses do not count, the gaps between words do.
        near(
            &[
                (true, 0.5),
                (false, 4.0),
                (true, 0.5),
                (false, 0.2),
                (true, 0.5),
            ],
            1.7,
        );
        // Sound all the time has nothing quiet to stand out from.
        near(&[(true, 6.0)], 6.0);
        assert_eq!(sound_seconds(&[]), 0.0);
    }

    #[test]
    fn a_slow_text_without_spaces_did_not_lose_words() {
        let japanese =
            segs(&["\u{4eca}\u{65e5}\u{306f}\u{826f}\u{3044}\u{5929}\u{6c17}\u{3067}\u{3059}"]);
        assert!(!lost_words(&japanese, 12.0));
    }

    #[test]
    fn a_punctuation_only_segment_skips_audio() {
        // rec_1794646961803: 25s of speech decoded as one segment [0s-30s] ",".
        assert!(skips_audio(&segs(&[","])));
        assert!(skips_audio(&segs(&["-", " Something that is missing"])));
        assert!(skips_audio(&segs(&[" Okay.", " . ", " And then"])));
        assert!(!skips_audio(&segs(&[" Okay, so.", " And then - fine."])));
        assert!(!skips_audio(&[]));
    }

    /// Listens as Bolo did before it looked for lost words.
    struct WithoutSecondListen<'a>(&'a WhisperStt);

    #[async_trait::async_trait]
    impl SttProvider for WithoutSecondListen<'_> {
        async fn transcribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            self.0.transcribe(wav_bytes).await
        }
        async fn retranscribe(&self, wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            self.0.retranscribe(wav_bytes).await
        }
    }

    /// Every dictation of a folder made by `scripts/stt-e2e/short_dictations.py`
    /// and `yeah_no.wav`, which the first listen gets right and a careful one
    /// does not. Five times each in one process, as the daemon does it.
    #[test]
    #[ignore = "needs BOLO_SHORT_DICTATIONS and the small.en model in HOME"]
    fn short_dictations_keep_their_words() {
        let made = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/stt-e2e");
        let dir = std::env::var("BOLO_SHORT_DICTATIONS").expect("BOLO_SHORT_DICTATIONS");
        let cfg = WhisperConfig {
            model: "small.en".to_string(),
            ..WhisperConfig::default()
        };
        let stt = WhisperStt::new(&cfg, "en").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut files: Vec<_> = [made, &dir]
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "wav"))
            .collect();
        files.sort();
        let (mut tries, mut failed_before, mut failed, mut worse) = (0, 0, 0, 0);
        let mut waits = Vec::new();
        for path in &files {
            let wav = std::fs::read(path).unwrap();
            let said = std::fs::read_to_string(path.with_extension("txt")).unwrap();
            // For noise, "[Silence]" is fine and a sentence is not.
            let fails = |text: &str| {
                if said.is_empty() {
                    !words(text).is_empty() && !text.starts_with(['(', '['])
                } else {
                    words(text).len() * 10 < words(&said).len() * 7
                }
            };
            for _ in 0..5 {
                let before = runtime
                    .block_on(crate::stt::transcribe_speech(
                        &WithoutSecondListen(&stt),
                        &wav,
                    ))
                    .unwrap();
                let text_before = before.as_ref().map_or(String::new(), |t| t.text.clone());
                let first = before.as_ref().map_or(0, |t| t.latency_ms) as u64;
                let t0 = Instant::now();
                let after = runtime.block_on(stt.find_lost_words(&wav, before));
                let limit = time_for_lost_words(Duration::from_millis(first));
                waits.push((t0.elapsed().saturating_sub(limit), t0.elapsed()));
                let text = after.map_or(String::new(), |t| t.text);
                tries += 1;
                failed_before += usize::from(fails(&text_before));
                if fails(&text) {
                    failed += 1;
                    println!("LOST {}: said {said:?}, heard {text:?}", path.display());
                }
                if fails(&text) && !fails(&text_before)
                    || repeats(&words(&text)) > repeats(&words(&text_before))
                {
                    worse += 1;
                    println!("WORSE {}: {text_before:?} became {text:?}", path.display());
                }
            }
        }
        println!("{tries} tries, failed with one listen {failed_before}, with a second {failed}");
        let over = waits.iter().max().unwrap().0;
        waits.sort_by_key(|&(_, wait)| wait);
        let wait = |share: f64| waits[((waits.len() - 1) as f64 * share) as usize].1;
        println!(
            "the second listen took {:?}, one in ten {:?}, at most {:?}; {over:?} over the limit",
            wait(0.5),
            wait(0.9),
            wait(1.0)
        );
        // The encoder of a long recording and a token cannot be interrupted.
        assert!(over < Duration::from_millis(500), "{over:?} over the limit");
        assert!(tries >= 120, "only {tries} tries");
        assert_eq!(worse, 0);
        assert!(
            failed * 50 <= tries,
            "{failed} of {tries} lost words or made some up"
        );
    }

    #[test]
    fn wav_bytes_to_f32_matches_hound_for_standard_wav() {
        let pcm: Vec<i16> = vec![0, 1, -1, 16384, -16384, 32767, -32768];
        let wav = crate::stt::groq::encode_wav_bytes(&pcm).unwrap();
        let fast = wav_bytes_to_f32(&wav).unwrap();
        let expected: Vec<f32> = hound::WavReader::new(std::io::Cursor::new(&wav))
            .unwrap()
            .into_samples::<i16>()
            .map(|s| s.unwrap() as f32 / 32768.0)
            .collect();
        assert_eq!(fast, expected);
    }

    #[test]
    fn optimal_whisper_threads_is_positive() {
        let t = optimal_whisper_threads();
        assert!(t >= 1);
    }
}
