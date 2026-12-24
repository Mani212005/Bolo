use anyhow::{anyhow, Context};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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

    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &stream_config,
            move |data: &[f32], _| {
                frames_seen.on_frames();
                send_mono_slice(&tx, data, channels)
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            &stream_config,
            move |data: &[i16], _| {
                frames_seen.on_frames();
                send_mono(&tx, data.iter().map(|&s| s as f32 / 32768.0), channels)
            },
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_input_stream(
            &stream_config,
            move |data: &[u16], _| {
                frames_seen.on_frames();
                send_mono(
                    &tx,
                    data.iter().map(|&s| (s as f32 - 32768.0) / 32768.0),
                    channels,
                )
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

/// Downmix interleaved f32 slice directly to mono in a single allocation.
fn send_mono_slice(tx: &Sender<Vec<f32>>, data: &[f32], channels: usize) {
    let mono = if channels <= 1 {
        data.to_vec()
    } else {
        let inv = 1.0 / channels as f32;
        let mut out = Vec::with_capacity(data.len() / channels);
        for frame in data.chunks_exact(channels) {
            out.push(frame.iter().sum::<f32>() * inv);
        }
        out
    };
    let _ = tx.send(mono);
}

/// Downmix interleaved samples to mono (average across channels) and send.
fn send_mono(tx: &Sender<Vec<f32>>, samples: impl Iterator<Item = f32>, channels: usize) {
    let samples: Vec<f32> = samples.collect();
    send_mono_slice(tx, &samples, channels);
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
}
