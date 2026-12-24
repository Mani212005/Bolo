//! What the live words are made of: which audio to decode next, and how the
//! results become one text. No engine and no clock in here, so it is tested
//! with plain numbers.
//!
//! The engine decodes whole stretches of audio, so the stretch being spoken is
//! decoded again and again as it grows (that is how "open whisper key" becomes
//! "Open Whisper keyboard"). A stretch is settled at a pause, or when it gets
//! long, and never decoded again; that keeps each pass short however long the
//! dictation is.

use crate::config::{PIPELINE_SAMPLE_RATE, VAD_CHUNK_SIZE};

const CHUNK_MS: u64 = VAD_CHUNK_SIZE as u64 * 1000 / PIPELINE_SAMPLE_RATE as u64;

/// Speech a stretch needs before it is decoded: less is guessed at.
const MIN_SPEECH_MS: u64 = 250;
/// New audio since the last pass that makes another worth it.
const STEP_MS: u64 = 300;
/// A pause this long settles the stretch before it.
const PAUSE_MS: u64 = 700;
/// Sound kept before the first word, so its start is not clipped.
const LEAD_MS: u64 = 300;
/// A stretch longer than this is cut at its quietest moment.
const LONG_MS: u64 = 12_000;

struct Chunk {
    speech: bool,
    level: f32,
}

/// The audio to decode, and what its text will be.
#[derive(Debug, PartialEq)]
pub struct Pass {
    /// 16 kHz mono samples.
    pub samples: Vec<f32>,
    /// The text of this pass is final: its audio is dropped.
    pub settles: bool,
}

#[derive(Default)]
pub struct Window {
    samples: Vec<f32>,
    chunks: Vec<Chunk>,
    /// Chunks already covered by the last pass.
    decoded: usize,
    /// Chunks the running pass settles.
    settling: usize,
    settled: String,
    current: String,
}

impl Window {
    /// One VAD chunk of 16-bit samples.
    pub fn push(&mut self, chunk: &[i16], speech: bool) {
        self.samples
            .extend(chunk.iter().map(|&s| f32::from(s) / 32768.0));
        self.chunks.push(Chunk {
            speech,
            level: crate::events::level_from_chunk(chunk),
        });
        // Nothing said yet: keep only the lead-in.
        if !speech && self.speech_ms(0) == 0 {
            let lead = (LEAD_MS / CHUNK_MS) as usize;
            self.drop_chunks(self.chunks.len().saturating_sub(lead));
        }
    }

    fn speech_ms(&self, from: usize) -> u64 {
        self.chunks[from..].iter().filter(|c| c.speech).count() as u64 * CHUNK_MS
    }

    fn drop_chunks(&mut self, n: usize) {
        self.chunks.drain(..n);
        self.samples.drain(..n * VAD_CHUNK_SIZE);
        self.decoded = self.decoded.saturating_sub(n);
    }

    fn pause_ms(&self) -> u64 {
        self.chunks.iter().rev().take_while(|c| !c.speech).count() as u64 * CHUNK_MS
    }

    /// The next pass, or `None` while there is nothing new to hear.
    pub fn next_pass(&mut self) -> Option<Pass> {
        if self.speech_ms(0) < MIN_SPEECH_MS {
            return None;
        }
        let len = self.chunks.len();
        let settle = if self.pause_ms() >= PAUSE_MS {
            len
        } else if len as u64 * CHUNK_MS >= LONG_MS {
            self.quietest_cut()
        } else {
            0
        };
        self.settling = settle;
        let end = if settle > 0 { settle } else { len };
        if settle == 0 {
            let new = (len - self.decoded) as u64 * CHUNK_MS;
            if new < STEP_MS || self.speech_ms(self.decoded) == 0 {
                return None;
            }
        }
        self.decoded = end;
        Some(Pass {
            samples: self.samples[..end * VAD_CHUNK_SIZE].to_vec(),
            settles: settle > 0,
        })
    }

    /// Where to cut a long stretch: the quietest 200 ms in its second half,
    /// leaving some audio after it to go on with.
    fn quietest_cut(&self) -> usize {
        let span = (200 / CHUNK_MS) as usize;
        let (from, to) = (self.chunks.len() / 2, self.chunks.len() * 9 / 10);
        (from..to)
            .min_by(|&a, &b| {
                let level =
                    |at: usize| -> f32 { self.chunks[at..at + span].iter().map(|c| c.level).sum() };
                level(a).total_cmp(&level(b))
            })
            .map_or(self.chunks.len(), |at| at + span / 2)
    }

    /// The text of the pass [`next_pass`](Self::next_pass) asked for. Returns
    /// the live words when they changed.
    pub fn decoded(&mut self, text: &str) -> Option<String> {
        let before = self.words();
        let text = clean(text);
        if self.settling > 0 {
            if !text.is_empty() {
                join(&mut self.settled, &text);
            }
            self.current.clear();
            self.drop_chunks(self.settling);
            self.settling = 0;
        } else if !text.is_empty() {
            // An empty pass is a stumble, not a retraction.
            self.current = text;
        }
        let after = self.words();
        (after != before).then_some(after)
    }

    pub fn words(&self) -> String {
        let mut words = self.settled.clone();
        join(&mut words, &self.current);
        words
    }
}

fn join(text: &mut String, more: &str) {
    if !text.is_empty() && !more.is_empty() {
        text.push(' ');
    }
    text.push_str(more);
}

/// Drops what the engine writes for sounds, "[BLANK_AUDIO]" or "(music)", and
/// a result without any word.
fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for c in text.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if crate::stt::has_words(&out) {
        out
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hear(window: &mut Window, ms: u64, speech: bool) {
        for _ in 0..ms.div_ceil(CHUNK_MS) {
            let level = if speech { 8000 } else { 20 };
            window.push(&[level; VAD_CHUNK_SIZE], speech);
        }
    }

    #[test]
    fn silence_is_never_decoded() {
        let mut w = Window::default();
        hear(&mut w, 60_000, false);
        assert_eq!(w.next_pass(), None);
        assert!(
            w.samples.len() <= 16 * LEAD_MS as usize,
            "only the lead-in is kept"
        );
    }

    #[test]
    fn words_grow_and_correct_themselves() {
        let mut w = Window::default();
        hear(&mut w, 500, true);
        assert!(!w.next_pass().unwrap().settles);
        assert_eq!(w.decoded(" open whisper key").unwrap(), "open whisper key");
        assert_eq!(w.next_pass(), None, "nothing new was heard");
        hear(&mut w, 500, true);
        let pass = w.next_pass().unwrap();
        assert_eq!(pass.samples.len(), w.samples.len(), "from the start again");
        assert_eq!(
            w.decoded("Open Whisper keyboard").unwrap(),
            "Open Whisper keyboard"
        );
        hear(&mut w, 500, true);
        w.next_pass().unwrap();
        assert_eq!(w.decoded(""), None, "a stumble takes nothing back");
        assert_eq!(w.words(), "Open Whisper keyboard");
    }

    #[test]
    fn a_pause_settles_what_came_before_it() {
        let mut w = Window::default();
        hear(&mut w, 1000, true);
        w.next_pass().unwrap();
        w.decoded("first");
        hear(&mut w, PAUSE_MS, false);
        assert!(w.next_pass().unwrap().settles);
        assert_eq!(w.decoded("First.").unwrap(), "First.");
        assert!(w.samples.is_empty());
        assert_eq!(w.next_pass(), None);
        hear(&mut w, 1000, true);
        assert!(!w.next_pass().unwrap().settles);
        assert_eq!(w.decoded("second").unwrap(), "First. second");
    }

    #[test]
    fn a_long_stretch_is_cut_at_its_quietest_moment() {
        let mut w = Window::default();
        hear(&mut w, 8000, true);
        hear(&mut w, 300, false);
        let quiet = w.chunks.len() * VAD_CHUNK_SIZE;
        hear(&mut w, LONG_MS - 8300, true);
        let pass = w.next_pass().unwrap();
        assert!(pass.settles);
        assert!(pass.samples.len() <= quiet && pass.samples.len() > quiet - 16 * 300);
        w.decoded("the first part");
        assert!(!w.samples.is_empty(), "the rest goes on");
        assert!(w.samples.len() < 16 * 6000);
        w.next_pass().unwrap();
        assert_eq!(w.decoded("and more").unwrap(), "the first part and more");
    }

    #[test]
    fn every_pass_stays_short_in_a_long_dictation() {
        let mut w = Window::default();
        for _ in 0..600 {
            hear(&mut w, 1000, true);
            if let Some(pass) = w.next_pass() {
                assert!(pass.samples.len() as u64 <= 16 * (LONG_MS + 1000));
                w.decoded("word");
            }
        }
    }

    #[test]
    fn sounds_and_lone_punctuation_are_not_words() {
        assert_eq!(clean(" [BLANK_AUDIO] "), "");
        assert_eq!(clean("(music) hello  there"), "hello there");
        assert_eq!(clean(","), "");
        assert_eq!(clean(" मीटिंग कल है।"), "मीटिंग कल है।");
    }
}
