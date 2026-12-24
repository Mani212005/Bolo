//! The local Whisper engine of the live words: a small model of its own that
//! understands more than English, on the GPU where there is one.

use anyhow::Context;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

/// Encoder positions per second of audio, and in a full 30 s window.
const POSITIONS_PER_S: usize = 50;
const FULL_WINDOW: usize = 1500;

pub struct Engine {
    ctx: WhisperContext,
    state: WhisperState,
    languages: Vec<String>,
    /// Set from another thread to end a running pass early.
    cancel: Arc<AtomicBool>,
    pub(super) min_positions: usize,
}

unsafe extern "C" fn cancelled(flag: *mut c_void) -> bool {
    (*(flag as *const AtomicBool)).load(Ordering::Relaxed)
}

impl Engine {
    pub fn load(
        model: &Path,
        languages: &[String],
        cancel: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        let mut params = WhisperContextParameters::default();
        params.flash_attn(true);
        let ctx =
            WhisperContext::new_with_params(model.to_str().context("non-utf8 model path")?, params)
                .with_context(|| format!("failed to load {}", model.display()))?;
        let state = ctx.create_state().context("whisper create_state failed")?;
        Ok(Self {
            ctx,
            state,
            languages: languages.to_vec(),
            cancel,
            min_positions: 512,
        })
    }

    /// The likeliest of the user's languages in `samples`.
    pub fn language(&mut self, samples: &[f32]) -> anyhow::Result<String> {
        anyhow::ensure!(!self.languages.is_empty(), "no live language configured");
        if self.languages.len() == 1 || !self.ctx.is_multilingual() {
            return Ok(self.languages[0].clone());
        }
        self.state.pcm_to_mel(samples, 4)?;
        let (_, odds) = self.state.lang_detect(0, 4)?;
        let odds_of = |name: &str| {
            whisper_rs::get_lang_id(name)
                .and_then(|id| odds.get(id as usize))
                .copied()
                .unwrap_or(0.0)
        };
        // Spoken Hindi and Urdu are one language to the ear; only the script differs.
        let odds_in = |name: &String| match name.as_str() {
            "hi" => odds_of("hi") + odds_of("ur"),
            name => odds_of(name),
        };
        Ok(self
            .languages
            .iter()
            .max_by(|a, b| odds_in(a).total_cmp(&odds_in(b)))
            .expect("not empty")
            .clone())
    }

    pub fn decode(&mut self, samples: &[f32], language: &str) -> anyhow::Result<String> {
        // whisper.cpp refuses less than a second.
        let mut samples = samples.to_vec();
        samples.resize(samples.len().max(17_600), 0.0);
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some(language));
        params.set_n_threads(4);
        params.set_no_timestamps(true);
        params.set_single_segment(true);
        params.set_no_context(true);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        // One try: a doubtful guess is corrected by the next pass anyway.
        params.set_temperature_inc(0.0);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        // The encoder always hears 30 s unless told how much there is.
        let positions = samples.len() * POSITIONS_PER_S / 16_000 + 64;
        params.set_audio_ctx(positions.clamp(self.min_positions, FULL_WINDOW) as i32);
        // whisper-rs's safe wrapper calls the closure through the wrong type.
        // SAFETY: the flag outlives the call below, and `cancelled` only reads it.
        unsafe {
            params.set_abort_callback(Some(cancelled));
            params.set_abort_callback_user_data(Arc::as_ptr(&self.cancel) as *mut c_void);
        }
        self.state.full(params, &samples)?;
        let mut text = String::new();
        for i in 0..self.state.full_n_segments() {
            let segment = self.state.get_segment(i).context("missing segment")?;
            text.push_str(&segment.to_str_lossy()?);
        }
        Ok(text)
    }
}
