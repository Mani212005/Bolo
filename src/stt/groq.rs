use super::{SttProvider, Transcript};
use crate::config::{GroqConfig, PIPELINE_SAMPLE_RATE};
use anyhow::{anyhow, Context};
use std::time::Instant;

const ENDPOINT: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
pub const CAPTURE_DUMP_PATH: &str = "/tmp/bolo_capture.wav";

pub struct GroqStt {
    client: reqwest::Client,
    api_key: String,
    config: GroqConfig,
}

impl GroqStt {
    pub fn new(config: GroqConfig) -> anyhow::Result<Self> {
        let api_key = crate::enhance::get_groq_api_key()?;
        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            config,
        })
    }

    fn form(&self, wav_bytes: Vec<u8>) -> anyhow::Result<reqwest::multipart::Form> {
        let mut form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(wav_bytes)
                    .file_name("audio.wav")
                    .mime_str("audio/wav")?,
            )
            .text("model", self.config.model.clone())
            .text("response_format", "json")
            .text("language", self.config.language.clone())
            .text("temperature", self.config.temperature.to_string());
        // Bias the model toward the user's vocabulary (names, jargon).
        if let Some(vocab) = crate::userdata::vocabulary_prompt() {
            eprintln!("[groq]    vocabulary prompt: {vocab}");
            form = form.text("prompt", vocab);
        }
        Ok(form)
    }

    async fn request_once(&self, wav_bytes: Vec<u8>) -> anyhow::Result<Transcript> {
        let t0 = Instant::now();
        let response = self
            .client
            .post(ENDPOINT)
            .bearer_auth(&self.api_key)
            .multipart(self.form(wav_bytes)?)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        let latency_ms = t0.elapsed().as_millis();

        if !status.is_success() {
            let hint = match status.as_u16() {
                401 => "bad or missing API key (check GROQ_API_KEY)",
                413 => "file too big (Groq caps uploads at 25 MB)",
                429 => "rate limited (free tier ~2,000 audio requests/day)",
                _ => "unexpected Groq error",
            };
            return Err(anyhow!("groq {status}: {hint}"));
        }

        let json: serde_json::Value =
            serde_json::from_str(&body).context("groq returned non-JSON body")?;
        let text = json
            .get("text")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("no `text` field in groq response"))?
            .trim()
            .to_string();
        eprintln!(
            "[groq]    status={} model={} latency_ms={}",
            status.as_u16(),
            self.config.model,
            latency_ms
        );
        Ok(Transcript {
            text,
            raw_json: body,
            latency_ms,
            skipped_audio: false,
        })
    }
}

#[async_trait::async_trait]
impl SttProvider for GroqStt {
    async fn transcribe(&self, wav_bytes: Vec<u8>) -> anyhow::Result<Transcript> {
        match self.request_once(wav_bytes.clone()).await {
            Ok(t) => Ok(t),
            // Retry once only on transport-level failures, not API errors.
            Err(e) if e.downcast_ref::<reqwest::Error>().is_some() => {
                eprintln!("[groq]    network error ({e}), retrying once…");
                self.request_once(wav_bytes).await
            }
            Err(e) => Err(e),
        }
    }
}

/// Encode 16kHz mono i16 PCM into an in-memory standard 44-byte RIFF/WAVE blob
/// without per-sample writer overhead or disk I/O.
pub fn encode_wav_bytes(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    let data_bytes = samples
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .context("recording exceeds WAV 4 GB limit")?;
    let riff_size = data_bytes
        .checked_add(36)
        .context("recording exceeds WAV 4 GB limit")?;
    let byte_rate = PIPELINE_SAMPLE_RATE * 2; // 16kHz * 1ch * 2 bytes/sample
    let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&PIPELINE_SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    bytes.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    #[cfg(target_endian = "little")]
    {
        // SAFETY: `samples` is a valid slice of initialized `i16` values on a
        // little-endian target, so reinterpreting its bytes is valid for reads.
        let raw = unsafe {
            std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), data_bytes as usize)
        };
        bytes.extend_from_slice(raw);
    }
    #[cfg(not(target_endian = "little"))]
    {
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
    }
    Ok(bytes)
}

/// Encode 16kHz mono i16 PCM into an in-memory WAV, and dump the exact bytes
/// to /tmp/bolo_capture.wav so the payload can be independently curl'd.
pub fn encode_wav(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    let bytes = encode_wav_bytes(samples)?;
    std::fs::write(CAPTURE_DUMP_PATH, &bytes)
        .with_context(|| format!("failed to write {CAPTURE_DUMP_PATH}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn encode_wav_bytes_matches_hound_byte_for_byte() {
        let samples: Vec<i16> = vec![0, 1, -1, 12345, -32768, 32767, 42, -99];
        let fast = encode_wav_bytes(&samples).unwrap();

        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: PIPELINE_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for &s in &samples {
                writer.write_sample(s).unwrap();
            }
            writer.finalize().unwrap();
        }
        assert_eq!(fast, cursor.into_inner());
    }
}
