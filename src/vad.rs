use crate::config::{VadConfig, PIPELINE_SAMPLE_RATE, VAD_CHUNK_SIZE};
use crate::resample::StreamResampler;
use anyhow::Context;
use crossbeam_channel::Receiver;
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use std::time::Duration;

/// Milliseconds represented by one VAD chunk (512 samples @ 16kHz = 32ms).
const CHUNK_MS: u64 = (VAD_CHUNK_SIZE as u64 * 1000) / PIPELINE_SAMPLE_RATE as u64;
const TRACE_EVERY_CHUNKS: u64 = 10;
/// A live input stream delivers a buffer every few milliseconds; none for
/// this long means the microphone stopped (unplugged, or its stream died
/// without saying so). Long enough for a Bluetooth headset to switch
/// profiles before its first samples.
const STREAM_STALL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Silence,
    Force,
    MaxCap,
    /// Segment ended by Alt+P; the dictation session stays open.
    Pause,
    /// Segment cut mid-speech to splice clipboard without dropping audio stream.
    Splice(String),
    /// The microphone failed mid-recording; what was heard is kept.
    Fault(String),
}

impl StopReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            StopReason::Silence => "silence",
            StopReason::Force => "force",
            StopReason::MaxCap => "maxcap",
            StopReason::Pause => "pause",
            StopReason::Splice(_) => "splice",
            StopReason::Fault(_) => "fault",
        }
    }
}

pub struct Utterance {
    /// Full utterance (preroll + speech + trailing audio), 16kHz mono i16.
    pub samples_16k: Vec<i16>,
    /// Mono samples received from the device at its native rate, for the
    /// [capture] evidence line.
    pub native_samples: u64,
    pub speech_ms: u64,
    #[allow(dead_code)]
    pub total_ms: u64,
    pub reason: StopReason,
}

pub enum Control {
    ForceStop,
    Pause,
    CutSegment(String),
    /// The input stream reported a fatal error.
    Fault(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    WaitingForSpeech,
    Speaking,
    TrailingSilence,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::WaitingForSpeech => "WaitingForSpeech",
            State::Speaking => "Speaking",
            State::TrailingSilence => "TrailingSilence",
        }
    }
}

/// Silero VAD v5, <https://github.com/snakers4/silero-vad>.
const MODEL: &[u8] = include_bytes!("../assets/vad/silero_vad.onnx");
/// The model reads each chunk together with this many samples from before it.
const CONTEXT: usize = 64;

/// One listener: what the model remembers, and the last samples it was given.
struct Listener {
    context: Vec<f32>,
    memory: Vec<f32>,
}

impl Listener {
    fn new(context: usize) -> Self {
        Self {
            context: vec![0.0; context],
            memory: vec![0.0; 2 * 128],
        }
    }

    /// How likely it is that there is speech in `chunk`.
    fn hear(&mut self, model: &mut Session, chunk: &[f32]) -> anyhow::Result<f32> {
        let mut input = std::mem::take(&mut self.context);
        let context = input.len();
        input.extend_from_slice(chunk);
        self.context = input[input.len() - context..].to_vec();
        let memory = std::mem::take(&mut self.memory);
        let outputs = model.run(ort::inputs![
            "input" => Tensor::from_array(([1, input.len()], input))?,
            "state" => Tensor::from_array(([2, 1, 128], memory))?,
            "sr" => Tensor::from_array(([1], vec![PIPELINE_SAMPLE_RATE as i64]))?,
        ])?;
        self.memory = outputs["stateN"].try_extract_tensor::<f32>()?.1.to_vec();
        Ok(outputs["output"].try_extract_tensor::<f32>()?.1[0])
    }
}

struct Detector {
    model: Session,
    listener: Listener,
    /// Listens without the context. It misses most quiet speech, but hears a
    /// few short words in noise that the other one misses.
    second: Listener,
}

impl Detector {
    fn new() -> anyhow::Result<Self> {
        let model = Session::builder()?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .commit_from_memory(MODEL)?;
        Ok(Self {
            model,
            listener: Listener::new(CONTEXT),
            second: Listener::new(0),
        })
    }

    fn reset(&mut self) {
        self.listener = Listener::new(CONTEXT);
        self.second = Listener::new(0);
    }

    /// How likely it is that there is speech in `chunk`. Until there was any,
    /// `waiting`, the second listener has a say too: a recording without
    /// speech is dropped, so one of them hearing it is enough to keep it.
    fn predict(&mut self, chunk: &[i16], waiting: bool) -> anyhow::Result<f32> {
        let chunk: Vec<f32> = chunk.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let heard = self.listener.hear(&mut self.model, &chunk)?;
        if !waiting {
            return Ok(heard);
        }
        Ok(heard.max(self.second.hear(&mut self.model, &chunk)?))
    }
}

/// Reusable VAD + resampler state held by the daemon's audio thread so
/// starting a recording never pays ONNX session init or sinc-table setup.
pub struct EndpointerResources {
    vad: Detector,
    resampler: Option<(u32, StreamResampler)>,
    resampled_buf: Vec<f32>,
}

impl EndpointerResources {
    pub fn new() -> anyhow::Result<Self> {
        let vad = Detector::new().context("failed to build Silero VAD")?;
        Ok(Self {
            vad,
            resampler: None,
            resampled_buf: Vec::with_capacity(2048),
        })
    }

    /// Whether each chunk of a 16 kHz recording has speech in it.
    #[cfg(test)]
    pub fn speech_chunks(&mut self, samples: &[i16]) -> Vec<bool> {
        self.vad.reset();
        let mut waiting = true;
        samples
            .as_chunks::<VAD_CHUNK_SIZE>()
            .0
            .iter()
            .map(|chunk| {
                let speech = self.vad.predict(chunk, waiting).unwrap() > 0.5;
                waiting &= !speech;
                speech
            })
            .collect()
    }

    fn prepare(&mut self, input_rate: u32) -> anyhow::Result<()> {
        self.vad.reset();
        self.resampled_buf.clear();
        match self.resampler.as_mut() {
            Some((rate, rs)) if *rate == input_rate => rs.reset(),
            _ => {
                self.resampler = Some((input_rate, StreamResampler::new(input_rate)?));
            }
        }
        Ok(())
    }
}

/// Runs the VAD endpointing loop until an endpoint is reached, then returns
/// the utterance. Blocks; intended for a dedicated worker thread.
///
/// `endpointing` false = M1 manual mode: VAD state is still traced, but only
/// ForceStop (or the max-utterance cap) ends the capture.
///
/// `on_chunk` is called once per 32 ms chunk (16 kHz mono) with whether the VAD
/// heard speech in it, for the live meter and the live words.
///
/// `on_speech` receives the utterance's samples as they are added to it, in
/// order and preroll included, so a caller can checkpoint speech while it is
/// recorded. The chunk that ends an utterance on silence is only in the
/// returned utterance.
///
/// A fatal stream error ([`Control::Fault`]) or no audio for [`STREAM_STALL`]
/// ends the utterance with [`StopReason::Fault`], keeping what was heard.
pub fn run_endpointer(
    audio_rx: Receiver<Vec<f32>>,
    control_rx: Receiver<Control>,
    config: &VadConfig,
    input_rate: u32,
    endpointing: bool,
    on_chunk: &dyn Fn(&[i16], bool),
    on_speech: &mut dyn FnMut(&[i16]),
) -> anyhow::Result<Utterance> {
    let mut resources = EndpointerResources::new()?;
    run_endpointer_with(
        audio_rx,
        control_rx,
        config,
        input_rate,
        endpointing,
        on_chunk,
        on_speech,
        &mut resources,
    )
}

/// Same as [`run_endpointer`], reusing pre-initialized VAD and resampler state.
#[allow(clippy::too_many_arguments)]
pub fn run_endpointer_with(
    audio_rx: Receiver<Vec<f32>>,
    control_rx: Receiver<Control>,
    config: &VadConfig,
    input_rate: u32,
    endpointing: bool,
    on_chunk: &dyn Fn(&[i16], bool),
    on_speech: &mut dyn FnMut(&[i16]),
    resources: &mut EndpointerResources,
) -> anyhow::Result<Utterance> {
    endpoint(
        audio_rx,
        control_rx,
        config,
        input_rate,
        endpointing,
        on_chunk,
        on_speech,
        resources,
        STREAM_STALL,
    )
}

#[allow(clippy::too_many_arguments)]
fn endpoint(
    audio_rx: Receiver<Vec<f32>>,
    control_rx: Receiver<Control>,
    config: &VadConfig,
    input_rate: u32,
    endpointing: bool,
    on_chunk: &dyn Fn(&[i16], bool),
    on_speech: &mut dyn FnMut(&[i16]),
    resources: &mut EndpointerResources,
    stream_stall: Duration,
) -> anyhow::Result<Utterance> {
    resources.prepare(input_rate)?;
    let vad = &mut resources.vad;
    let resampler = &mut resources.resampler.as_mut().expect("resampler prepared").1;
    let resampled_buf = &mut resources.resampled_buf;

    let preroll_samples = (config.preroll_ms * PIPELINE_SAMPLE_RATE as u64 / 1000) as usize;
    let mut preroll: Vec<i16> = Vec::with_capacity(preroll_samples + VAD_CHUNK_SIZE);
    let mut utterance: Vec<i16> = Vec::new();
    // How much of `utterance` went to `on_speech`.
    let mut checkpointed: usize = 0;
    let mut chunk_buf: Vec<i16> = Vec::with_capacity(VAD_CHUNK_SIZE * 4);
    let mut chunk_pos: usize = 0;

    let mut state = State::WaitingForSpeech;
    let mut speech_ms: u64 = 0;
    let mut silence_ms: u64 = 0;
    let mut total_ms: u64 = 0;
    let mut chunks: u64 = 0;
    let mut native_samples: u64 = 0;

    let trace = |t_ms: u64, prob: f32, state: State, speech_ms: u64, silence_ms: u64| {
        eprintln!(
            "[vad] t={:.2}s prob={:.2} state={} speech_ms={} silence_ms={}",
            t_ms as f64 / 1000.0,
            prob,
            state.as_str(),
            speech_ms,
            silence_ms
        );
    };

    let finish = |reason: StopReason,
                  native_samples: u64,
                  mut preroll: Vec<i16>,
                  utterance: Vec<i16>,
                  speech_ms: u64,
                  total_ms: u64| {
        // If we never left WaitingForSpeech, the audio so far lives in preroll.
        let samples_16k = if utterance.is_empty() {
            preroll
        } else {
            let mut all = std::mem::take(&mut preroll);
            all.extend_from_slice(&utterance);
            // preroll was already folded in at speech onset; `preroll` is
            // empty here, this just avoids a clone.
            all
        };
        eprintln!(
            "[endpoint] reason={} total_ms={} speech_ms={}",
            reason.as_str(),
            total_ms,
            speech_ms
        );
        Utterance {
            samples_16k,
            native_samples,
            speech_ms,
            total_ms,
            reason,
        }
    };

    loop {
        crossbeam_channel::select! {
            recv(control_rx) -> msg => {
                match msg {
                    Ok(Control::ForceStop) => {
                        return Ok(finish(StopReason::Force, native_samples, preroll, utterance, speech_ms, total_ms));
                    }
                    Ok(Control::Pause) => {
                        return Ok(finish(StopReason::Pause, native_samples, preroll, utterance, speech_ms, total_ms));
                    }
                    Ok(Control::CutSegment(text)) => {
                        return Ok(finish(StopReason::Splice(text), native_samples, preroll, utterance, speech_ms, total_ms));
                    }
                    Ok(Control::Fault(why)) => {
                        eprintln!("[vad] microphone fault: {why}");
                        return Ok(finish(StopReason::Fault(why), native_samples, preroll, utterance, speech_ms, total_ms));
                    }
                    Err(_) => {}
                }
            }
            recv(audio_rx) -> msg => {
                let Ok(native) = msg else {
                    // Audio stream ended unexpectedly; treat as force stop.
                    return Ok(finish(StopReason::Force, native_samples, preroll, utterance, speech_ms, total_ms));
                };
                native_samples += native.len() as u64;
                resampled_buf.clear();
                resampler.process_into(&native, resampled_buf)?;
                if chunk_pos == chunk_buf.len() {
                    chunk_buf.clear();
                    chunk_pos = 0;
                }
                chunk_buf.extend(resampled_buf.iter().map(|&s| {
                    (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
                }));

                while chunk_buf.len() - chunk_pos >= VAD_CHUNK_SIZE {
                    let chunk = &chunk_buf[chunk_pos..chunk_pos + VAD_CHUNK_SIZE];
                    chunk_pos += VAD_CHUNK_SIZE;
                    let prob = vad.predict(chunk, state == State::WaitingForSpeech)?;
                    let is_speech = prob > config.speech_threshold;
                    on_chunk(chunk, is_speech);
                    chunks += 1;
                    total_ms += CHUNK_MS;

                    let prev_state = state;
                    match state {
                        State::WaitingForSpeech => {
                            if is_speech {
                                // Prepend preroll so the first word isn't clipped.
                                utterance.append(&mut preroll);
                                utterance.extend_from_slice(chunk);
                                state = State::Speaking;
                                speech_ms += CHUNK_MS;
                            } else {
                                preroll.extend_from_slice(chunk);
                                let excess = preroll.len().saturating_sub(preroll_samples);
                                if excess > 0 {
                                    preroll.drain(..excess);
                                }
                            }
                        }
                        State::Speaking | State::TrailingSilence => {
                            utterance.extend_from_slice(chunk);
                            if is_speech {
                                speech_ms += CHUNK_MS;
                                silence_ms = 0;
                                state = State::Speaking;
                            } else {
                                silence_ms += CHUNK_MS;
                                let armed = speech_ms >= config.min_speech_ms;
                                if armed {
                                    state = State::TrailingSilence;
                                }
                                if endpointing && armed && silence_ms >= config.endpoint_silence_ms {
                                    trace(total_ms, prob, state, speech_ms, silence_ms);
                                    return Ok(finish(
                                        StopReason::Silence, native_samples, preroll, utterance, speech_ms, total_ms,
                                    ));
                                }
                            }
                        }
                    }

                    if state != prev_state || chunks.is_multiple_of(TRACE_EVERY_CHUNKS) {
                        trace(total_ms, prob, state, speech_ms, silence_ms);
                    }

                    if utterance.len() > checkpointed {
                        on_speech(&utterance[checkpointed..]);
                        checkpointed = utterance.len();
                    }

                    if total_ms >= config.max_utterance_ms {
                        return Ok(finish(StopReason::MaxCap, native_samples, preroll, utterance, speech_ms, total_ms));
                    }
                }
                if chunk_pos >= VAD_CHUNK_SIZE * 8 {
                    chunk_buf.drain(..chunk_pos);
                    chunk_pos = 0;
                }
            }
            default(stream_stall) => {
                let why = format!("no audio from the microphone for {}s", stream_stall.as_secs_f32());
                eprintln!("[vad] microphone fault: {why}");
                return Ok(finish(StopReason::Fault(why), native_samples, preroll, utterance, speech_ms, total_ms));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Every chunk counts as speech, so all audio lands in the utterance.
    fn always_speech() -> VadConfig {
        VadConfig {
            speech_threshold: -1.0,
            endpoint_silence_ms: 3000,
            min_speech_ms: 300,
            preroll_ms: 300,
            max_utterance_ms: 60_000,
            auto_endpoint: false,
        }
    }

    /// Runs the endpointer on its own thread over `seconds` of a synthetic
    /// tone, then lets `after` act on the control channel or leave the stream
    /// silent. Returns the utterance and everything `on_speech` saw.
    fn endpoint_tone(
        seconds: f32,
        stall: Duration,
        after: impl FnOnce(&crossbeam_channel::Sender<Control>),
    ) -> (Utterance, Vec<i16>, Duration) {
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let queued = audio_rx.clone();
        let (control_tx, control_rx) = crossbeam_channel::unbounded();
        let worker = std::thread::spawn(move || {
            let mut resources = EndpointerResources::new().unwrap();
            let mut seen = Vec::new();
            let utt = endpoint(
                audio_rx,
                control_rx,
                &always_speech(),
                PIPELINE_SAMPLE_RATE,
                false,
                &|_, _| {},
                &mut |samples| seen.extend_from_slice(samples),
                &mut resources,
                stall,
            )
            .unwrap();
            (utt, seen)
        });
        let total = (seconds * PIPELINE_SAMPLE_RATE as f32) as usize;
        let tone: Vec<f32> = (0..total).map(|i| (i as f32 * 0.07).sin() * 0.3).collect();
        for block in tone.chunks(160) {
            audio_tx.send(block.to_vec()).unwrap();
        }
        // Once the endpointer has taken every block, it finishes the last one
        // before it next looks at the control channel: `after` acts on a
        // fully processed stream, however slowly the worker started.
        let until = Instant::now() + Duration::from_secs(60);
        while !queued.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(queued.is_empty(), "the endpointer never took the audio");
        drop(queued);
        let t0 = Instant::now();
        after(&control_tx);
        let (utt, seen) = worker.join().unwrap();
        // The audio sender lives until here: only the watchdog or a control
        // message can have ended the utterance.
        drop(audio_tx);
        (utt, seen, t0.elapsed())
    }

    /// The most likely speech in a made-up clip, for each listener alone and
    /// for the detector.
    fn heard(wav: &[u8]) -> (f32, f32, f32) {
        let samples: Vec<i16> = hound::WavReader::new(wav)
            .unwrap()
            .into_samples()
            .map(Result::unwrap)
            .collect();
        let floats: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let mut detector = Detector::new().unwrap();
        let mut alone = |context| {
            let mut listener = Listener::new(context);
            floats
                .as_chunks::<VAD_CHUNK_SIZE>()
                .0
                .iter()
                .map(|chunk| listener.hear(&mut detector.model, chunk).unwrap())
                .fold(0.0, f32::max)
        };
        let (without, with) = (alone(0), alone(CONTEXT));
        let either = samples
            .as_chunks::<VAD_CHUNK_SIZE>()
            .0
            .iter()
            .map(|chunk| detector.predict(chunk, true).unwrap())
            .fold(0.0, f32::max);
        (without, with, either)
    }

    #[test]
    fn speech_that_only_one_listener_hears_is_heard() {
        let (without, with, either) =
            heard(include_bytes!("../assets/vad/missed-without-context.wav"));
        assert!(without < 0.5 && with > 0.5, "{without} {with}");
        assert_eq!(either, with);

        let (without, with, either) =
            heard(include_bytes!("../assets/vad/missed-with-context.wav"));
        assert!(without > 0.5 && with < 0.5, "{without} {with}");
        assert_eq!(either, without);
    }

    #[test]
    fn a_microphone_fault_ends_the_utterance_and_keeps_what_was_heard() {
        let (utt, seen, _) = endpoint_tone(1.0, Duration::from_secs(60), |control| {
            control
                .send(Control::Fault("device unplugged".to_string()))
                .unwrap();
        });
        assert_eq!(
            utt.reason,
            StopReason::Fault("device unplugged".to_string())
        );
        assert!(utt.speech_ms >= 900, "speech_ms={}", utt.speech_ms);
        // Everything heard was offered for checkpointing, in order.
        assert_eq!(seen, utt.samples_16k);
    }

    #[test]
    fn a_stream_that_stops_delivering_audio_is_a_fault() {
        let (utt, seen, waited) = endpoint_tone(1.0, Duration::from_millis(400), |_| {});
        assert!(
            matches!(&utt.reason, StopReason::Fault(why) if why.contains("no audio")),
            "{:?}",
            utt.reason
        );
        assert!(waited < Duration::from_secs(5), "waited {waited:?}");
        assert!(utt.speech_ms >= 900);
        assert_eq!(seen, utt.samples_16k);
    }
}
