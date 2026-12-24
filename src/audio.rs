use anyhow::{anyhow, Context};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, Sender, TrySendError};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Capture chunks the microphone may get ahead of the recorder by. A device
/// delivers one chunk every 10-25 ms, so this is well over a minute of audio
/// (about 16 MB at 48 kHz): only a stalled recorder ever fills it.
pub const CAPTURE_QUEUE_CHUNKS: usize = 4096;

/// The channel `start_capture` pushes into. Bounded: when the recorder stalls,
/// new audio is dropped and logged instead of piling up in memory.
pub fn capture_channel() -> (Sender<Vec<f32>>, Receiver<Vec<f32>>) {
    crossbeam_channel::bounded(CAPTURE_QUEUE_CHUNKS)
}

pub struct CaptureInfo {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Starts capturing from the default input device. Mono-downmixed f32 frames
/// at the native device rate are pushed into `tx`.
///
/// The returned `cpal::Stream` is !Send: the caller must keep it alive on the
/// thread that called this function until capture should stop (grill item #5).
pub fn start_capture(tx: Sender<Vec<f32>>) -> anyhow::Result<(cpal::Stream, CaptureInfo)> {
    start_capture_with_faults(tx, |_| {})
}

/// [`start_capture`], calling `on_fault` (at most once) when the stream fails
/// for good, so the recording can end with what it heard instead of waiting
/// on a dead stream. See [`FaultDetector`] for what counts as failing for
/// good. Every stream error is logged.
pub fn start_capture_with_faults(
    tx: Sender<Vec<f32>>,
    on_fault: impl Fn(String) + Send + 'static,
) -> anyhow::Result<(cpal::Stream, CaptureInfo)> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no default input device"))?;
    let device_name = device.name().unwrap_or_else(|_| "<unknown>".into());
    let config = device
        .default_input_config()
        .context("no default input config")?;

    let info = CaptureInfo {
        device_name,
        sample_rate: config.sample_rate().0,
        channels: config.channels(),
    };
    let channels = info.channels as usize;
    // A dead stream can report the same error thousands of times a second
    // until it is dropped: log it at most once a second.
    let mut unreported: u64 = 0;
    let mut last_report: Option<Instant> = None;
    let faults = Arc::new(FaultDetector::default());
    let frames_seen = Arc::clone(&faults);
    let err_fn = move |e: cpal::StreamError| {
        if last_report.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            if unreported > 0 {
                eprintln!("[audio] stream error: {e} (+{unreported} since the last report)");
            } else {
                eprintln!("[audio] stream error: {e}");
            }
            unreported = 0;
            last_report = Some(Instant::now());
        } else {
            unreported += 1;
        }
        let device_gone = matches!(e, cpal::StreamError::DeviceNotAvailable);
        if faults.on_error(device_gone) {
            if device_gone {
                on_fault(e.to_string());
            } else {
                on_fault(format!(
                    "{e} ({FAULT_AFTER_ERRORS} stream errors in a row with no audio)"
                ));
            }
        }
    };
    let stream_config: cpal::StreamConfig = config.clone().into();

    let mut sink = Sink::new(tx);

    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &stream_config,
            move |data: &[f32], _| {
                frames_seen.on_frames();
                sink.push(mono_slice(data, channels))
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            &stream_config,
            move |data: &[i16], _| {
                frames_seen.on_frames();
                sink.push(mono(data.iter().map(|&s| s as f32 / 32768.0), channels))
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_input_stream(
            &stream_config,
            move |data: &[u16], _| {
                frames_seen.on_frames();
                sink.push(mono(
                    data.iter().map(|&s| (s as f32 - 32768.0) / 32768.0),
                    channels,
                ))
            },
            err_fn,
            None,
        )?,
        other => return Err(anyhow!("unsupported sample format: {other:?}")),
    };
    stream.play().context("failed to start input stream")?;
    Ok((stream, info))
}

/// Consecutive stream errors, with no audio callback in between, after which
/// a stream counts as dead. 3 because a dead ALSA/Pulse stream (Linux, where
/// cpal only reports `BackendSpecific` errors such as `POLLERR`, never
/// `DeviceNotAvailable`) reports errors back-to-back thousands of times a
/// second, while a transient xrun reports once and frames resume.
const FAULT_AFTER_ERRORS: u32 = 3;

/// Decides when stream errors mean the microphone is gone. Shared between the
/// data callback ([`FaultDetector::on_frames`]) and the error callback
/// ([`FaultDetector::on_error`]), which cpal may run on different threads.
#[derive(Default)]
struct FaultDetector {
    errors_without_audio: AtomicU32,
    faulted: AtomicBool,
}

impl FaultDetector {
    /// Audio arrived: the stream is alive, so earlier errors were transient.
    fn on_frames(&self) {
        self.errors_without_audio.store(0, Ordering::Relaxed);
    }

    /// A stream error. Returns true when the stream should be treated as
    /// failed: right away when the device went away, otherwise after
    /// [`FAULT_AFTER_ERRORS`] errors in a row with no audio. True at most once.
    fn on_error(&self, device_gone: bool) -> bool {
        let in_a_row = self.errors_without_audio.fetch_add(1, Ordering::Relaxed) + 1;
        if !device_gone && in_a_row < FAULT_AFTER_ERRORS {
            return false;
        }
        !self.faulted.swap(true, Ordering::Relaxed)
    }
}

/// The capture callback's end of the channel. It never blocks the audio
/// thread: a full queue drops the chunk, says so once, and counts the rest.
struct Sink {
    tx: Sender<Vec<f32>>,
    dropped_chunks: u64,
    dropped_samples: u64,
}

impl Sink {
    fn new(tx: Sender<Vec<f32>>) -> Self {
        Self {
            tx,
            dropped_chunks: 0,
            dropped_samples: 0,
        }
    }

    fn push(&mut self, mono: Vec<f32>) {
        match self.tx.try_send(mono) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(chunk)) => {
                if self.dropped_chunks == 0 {
                    eprintln!(
                        "[audio] capture queue full ({CAPTURE_QUEUE_CHUNKS} chunks): the recorder stalled, dropping audio"
                    );
                }
                self.dropped_chunks += 1;
                self.dropped_samples += chunk.len() as u64;
            }
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if self.dropped_chunks > 0 {
            eprintln!(
                "[audio] dropped {} chunks ({} samples) while the capture queue was full",
                self.dropped_chunks, self.dropped_samples
            );
        }
    }
}

/// Downmix an interleaved f32 slice to mono in a single allocation.
fn mono_slice(data: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        data.to_vec()
    } else {
        let inv = 1.0 / channels as f32;
        let mut out = Vec::with_capacity(data.len() / channels);
        for frame in data.chunks_exact(channels) {
            out.push(frame.iter().sum::<f32>() * inv);
        }
        out
    }
}

/// Downmix interleaved samples to mono (average across channels).
fn mono(samples: impl Iterator<Item = f32>, channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.collect();
    }
    let samples: Vec<f32> = samples.collect();
    mono_slice(&samples, channels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_stream_error_keeps_recording() {
        let d = FaultDetector::default();
        assert!(!d.on_error(false));
        d.on_frames();
        assert!(!d.on_error(false));
    }

    #[test]
    fn repeated_stream_errors_with_no_audio_fault_once() {
        let d = FaultDetector::default();
        assert!(!d.on_error(false));
        assert!(!d.on_error(false));
        assert!(d.on_error(false));
        // A dead stream keeps erroring: the fault is raised only once.
        assert!(!d.on_error(false));
        assert!(!d.on_error(true));
    }

    #[test]
    fn stream_errors_interleaved_with_audio_keep_recording() {
        let d = FaultDetector::default();
        for _ in 0..100 {
            assert!(!d.on_error(false));
            assert!(!d.on_error(false));
            d.on_frames();
        }
    }

    #[test]
    fn a_device_that_went_away_faults_immediately_and_once() {
        let d = FaultDetector::default();
        assert!(d.on_error(true));
        assert!(!d.on_error(true));
        assert!(!d.on_error(false));
    }

    #[test]
    fn the_capture_channel_is_bounded() {
        let (tx, _rx) = capture_channel();
        assert_eq!(tx.capacity(), Some(CAPTURE_QUEUE_CHUNKS));
    }

    #[test]
    fn a_stalled_recorder_drops_new_audio_and_counts_it() {
        let (tx, rx) = crossbeam_channel::bounded(2);
        let mut sink = Sink::new(tx);
        for n in 1..=5 {
            sink.push(vec![n as f32; 10]);
        }
        assert_eq!(rx.len(), 2);
        assert_eq!((sink.dropped_chunks, sink.dropped_samples), (3, 30));
        // The oldest audio is kept, in order.
        assert_eq!(rx.recv().unwrap()[0], 1.0);
        assert_eq!(rx.recv().unwrap()[0], 2.0);
        // Room again: the next chunk goes through.
        sink.push(vec![6.0; 10]);
        assert_eq!(rx.recv().unwrap()[0], 6.0);
    }

    #[test]
    fn a_closed_recorder_is_not_a_drop() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        drop(rx);
        let mut sink = Sink::new(tx);
        sink.push(vec![0.0; 10]);
        assert_eq!(sink.dropped_chunks, 0);
    }

    #[test]
    fn stereo_is_averaged_to_mono() {
        assert_eq!(mono_slice(&[1.0, 0.0, 0.5, 0.5], 2), vec![0.5, 0.5]);
        assert_eq!(mono([0.25, 0.75].into_iter(), 1), vec![0.25, 0.75]);
    }
}
