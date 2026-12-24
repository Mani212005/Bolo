//! Compares live-word engines on sample recordings, on a virtual clock: the
//! audio "plays" at its real pace, and each pass takes as long as it took.
//!
//!   BOLO_LIVE_MODEL=ggml-small-q5_1.bin BOLO_LIVE_SAMPLES=dir \
//!     cargo test live_words_measure -- --ignored --nocapture
//!
//! `dir` holds 16 kHz mono `name.wav` files with their text in `name.txt`.

use super::engine::Engine;
use super::window::Window;
use crate::config::VAD_CHUNK_SIZE;
use std::path::Path;
use std::time::Instant;

fn cpu_seconds() -> f64 {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        s(usage.ru_utime) + s(usage.ru_stime)
    }
}

fn plain(text: &str) -> Vec<char> {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || !c.is_ascii() && !"।".contains(*c))
        .collect()
}

/// Letter error rate, which treats Hindi and English alike.
fn errors(got: &str, want: &str) -> f64 {
    let (got, want) = (plain(got), plain(want));
    let mut row: Vec<usize> = (0..=want.len()).collect();
    for (i, g) in got.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, w) in want.iter().enumerate() {
            let change = diagonal + usize::from(g != w);
            diagonal = row[j + 1];
            row[j + 1] = change.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[want.len()] as f64 / want.len().max(1) as f64
}

#[test]
#[ignore = "benchmark: needs BOLO_LIVE_MODEL and BOLO_LIVE_SAMPLES"]
fn live_words_measure() {
    let model = std::env::var("BOLO_LIVE_MODEL").unwrap();
    let dir = std::env::var("BOLO_LIVE_SAMPLES").unwrap();
    let verbose = std::env::var_os("BOLO_LIVE_VERBOSE").is_some();
    let languages: Vec<String> = std::env::var("BOLO_LIVE_LANGUAGES")
        .unwrap_or("en,hi".into())
        .split(',')
        .map(String::from)
        .collect();
    let t0 = Instant::now();
    let mut engine = Engine::load(Path::new(&model), &languages, Default::default()).unwrap();
    if let Ok(n) = std::env::var("BOLO_LIVE_POSITIONS") {
        engine.min_positions = n.parse().unwrap();
    }
    engine.decode(&vec![0.0; 16_000], &languages[0]).unwrap();
    println!("model {model} ready in {} ms", t0.elapsed().as_millis());
    let mut vad = voice_activity_detector::VoiceActivityDetector::builder()
        .sample_rate(16_000)
        .chunk_size(VAD_CHUNK_SIZE)
        .build()
        .unwrap();
    println!("| sample | first word s | passes | median pass ms | max pass ms | words changed | letter errors | CPU % |");
    println!("|---|---|---|---|---|---|---|---|");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wav"))
        .collect();
    files.sort();
    for wav in files {
        vad.reset();
        let samples: Vec<i16> = hound::WavReader::open(&wav)
            .unwrap()
            .into_samples()
            .map(Result::unwrap)
            .chain(std::iter::repeat_n(0, 16_000))
            .collect();
        let want = std::fs::read_to_string(wav.with_extension("txt")).unwrap();
        let mut window = Window::default();
        let (mut free_at, mut onset, mut first) = (0.0f64, None, None);
        let (mut took, mut shown, mut changed) = (Vec::new(), Vec::<String>::new(), 0);
        let mut language: Option<String> = None;
        let mut pending: Option<(f64, String)> = None;
        let cpu = cpu_seconds();
        for (i, chunk) in samples.chunks_exact(VAD_CHUNK_SIZE).enumerate() {
            let now = (i + 1) as f64 * 0.032;
            let speech = vad.predict(chunk.iter().copied()) > 0.5;
            if speech {
                onset.get_or_insert(now);
            }
            window.push(chunk, speech);
            if now < free_at {
                continue;
            }
            if let Some((at, words)) = pending.take() {
                first.get_or_insert(at);
                let new: Vec<String> = words.split_whitespace().map(String::from).collect();
                let kept = shown.iter().zip(&new).filter(|(a, b)| a == b).count();
                changed += shown.len() - kept;
                shown = new;
                if verbose {
                    println!("  {at:5.2}s {words}");
                }
            }
            if let Some(pass) = window.next_pass() {
                let t = Instant::now();
                if language.is_none() || pass.samples.len() < 16_000 * 3 {
                    language = Some(engine.language(&pass.samples).unwrap());
                }
                let text = engine
                    .decode(&pass.samples, language.as_deref().unwrap())
                    .unwrap();
                let ms = t.elapsed().as_secs_f64();
                if pass.settles {
                    language = None;
                }
                took.push(ms);
                free_at = now + ms;
                if let Some(words) = window.decoded(&text) {
                    pending = Some((free_at, words));
                }
            }
        }
        let seconds = samples.len() as f64 / 16_000.0;
        took.sort_by(f64::total_cmp);
        println!(
            "| {} | {:.2} | {} | {:.0} | {:.0} | {} of {} | {:.0}% | {:.0} |",
            wav.file_stem().unwrap().to_string_lossy(),
            first.unwrap_or(f64::NAN) - onset.unwrap_or(0.0),
            took.len(),
            took[took.len() / 2] * 1e3,
            took[took.len() - 1] * 1e3,
            changed,
            shown.len(),
            errors(&window.words(), &want) * 100.0,
            (cpu_seconds() - cpu) / seconds * 100.0,
        );
        println!("  final: {}", window.words());
    }
    let mut info: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut info) };
    println!("peak memory {} MB", info.ru_maxrss / 1024 / 1024);
}
