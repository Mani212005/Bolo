//! Text embeddings and the rules for running model work.
//!
//! Two embedders, one trait:
//! * `HashEmbedder` is built in. It hashes words, word pairs and character
//!   trigrams into a fixed vector, so it needs no model, no disk and no network,
//!   and it tolerates a misspelt word. It is the default.
//! * `OllamaEmbedder` (`nomic-embed-text`, 0.3 GB) talks to an `ollama` on this
//!   machine only: `LoopbackUrl` refuses any other host when the config is parsed.
//!
//! Nothing here can reach a hosted API.

use super::text;
use anyhow::{bail, Context};
pub use kernels::dot;

/// The one local model the library uses. Install it yourself: `ollama pull nomic-embed-text`.
pub const MODEL_NAME: &str = "nomic-embed-text";
/// Sync refuses model work below this much free disk.
pub const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// An `http://` URL whose host is this machine. A hosted URL cannot be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackUrl(String);

impl LoopbackUrl {
    pub fn parse(s: &str) -> anyhow::Result<LoopbackUrl> {
        let rest = s
            .strip_prefix("http://")
            .with_context(|| format!("model host must start with http:// ({s:?})"))?;
        let authority = rest.split('/').next().unwrap_or("");
        if authority.contains('@') {
            bail!("model host must not carry credentials");
        }
        let host = if let Some(v6) = authority.strip_prefix('[') {
            v6.split(']').next().unwrap_or("")
        } else {
            authority.rsplit_once(':').map_or(authority, |(h, _)| h)
        };
        if !matches!(host, "127.0.0.1" | "::1" | "localhost") {
            bail!("model host {host:?} is not on this machine: the library only talks to 127.0.0.1, ::1 or localhost");
        }
        Ok(LoopbackUrl(s.trim_end_matches('/').to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Document,
    Query,
}

pub trait Embedder: Send + Sync {
    /// Names the model and its settings: cached vectors are valid only for it.
    fn fingerprint(&self) -> String;
    fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>>;
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub struct HashEmbedder {
    pub dim: usize,
}

impl Default for HashEmbedder {
    fn default() -> Self {
        HashEmbedder { dim: 256 }
    }
}

impl HashEmbedder {
    pub fn vector(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0f32; self.dim];
        let words: Vec<String> = text::tokenize(text)
            .into_iter()
            .map(|t| t.lower)
            .filter(|w| !text::is_stopword(w))
            .collect();
        let mut add = |feature: &str, weight: f32| {
            let h = fnv(feature);
            let idx = (h % self.dim as u64) as usize;
            let sign = if (h >> 40) & 1 == 0 { 1.0 } else { -1.0 };
            v[idx] += sign * weight;
        };
        for w in &words {
            add(w, 1.0);
            let chars: Vec<char> = w.chars().collect();
            if chars.len() >= 5 {
                for tri in chars.windows(3) {
                    add(&format!("#{}", tri.iter().collect::<String>()), 0.3);
                }
            }
        }
        for pair in words.windows(2) {
            add(&format!("{} {}", pair[0], pair[1]), 0.7);
        }
        normalize(&mut v);
        v
    }
}

impl Embedder for HashEmbedder {
    fn fingerprint(&self) -> String {
        format!("hash-{}-v1", self.dim)
    }

    fn embed(&self, texts: &[String], _kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }
}

pub fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// The normalized sum of `vectors`, added in order into `dim` zeros. All zeros
/// when there are no vectors.
pub fn centroid<V: AsRef<[f32]>>(dim: usize, vectors: impl IntoIterator<Item = V>) -> Vec<f32> {
    let mut sum = vec![0f32; dim];
    for v in vectors {
        for (s, x) in sum.iter_mut().zip(v.as_ref()) {
            *s += x;
        }
    }
    normalize(&mut sum);
    sum
}

// ---- ollama on this machine ----

pub struct OllamaEmbedder {
    pub base: LoopbackUrl,
}

impl OllamaEmbedder {
    pub fn new(base: LoopbackUrl) -> Self {
        OllamaEmbedder { base }
    }

    /// Whether the server answers and has the model.
    pub fn available(&self) -> bool {
        let url = format!("{}/api/tags", self.base.as_str());
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .ok()?;
            let resp = client.get(url).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let body: serde_json::Value = resp.json().await.ok()?;
            Some(body["models"].as_array()?.iter().any(|m| {
                m["name"]
                    .as_str()
                    .is_some_and(|n| n.split(':').next() == Some(MODEL_NAME))
            }))
        })
        .unwrap_or(false)
    }
}

impl Embedder for OllamaEmbedder {
    fn fingerprint(&self) -> String {
        format!("ollama-{MODEL_NAME}-v1")
    }

    fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        let prefix = match kind {
            EmbedKind::Document => "search_document: ",
            EmbedKind::Query => "search_query: ",
        };
        let input: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        let url = format!("{}/api/embed", self.base.as_str());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let body: serde_json::Value = rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?;
            let resp = client
                .post(url)
                .json(&serde_json::json!({ "model": MODEL_NAME, "input": input }))
                .send()
                .await?;
            if !resp.status().is_success() {
                bail!("ollama answered {}", resp.status());
            }
            anyhow::Ok(resp.json().await?)
        })?;
        let vectors = body["embeddings"]
            .as_array()
            .context("ollama reply has no embeddings")?;
        if vectors.len() != texts.len() {
            bail!(
                "ollama returned {} vectors for {} texts",
                vectors.len(),
                texts.len()
            );
        }
        vectors
            .iter()
            .map(|v| {
                let mut out: Vec<f32> = v
                    .as_array()
                    .context("bad embedding")?
                    .iter()
                    .map(|x| x.as_f64().unwrap_or(0.0) as f32)
                    .collect();
                normalize(&mut out);
                Ok(out)
            })
            .collect()
    }
}

// ---- compact storage: f16 ----

pub fn f32_to_f16(x: f32) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = mant | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = (m >> shift) as u16;
        let round = (m >> (shift - 1)) & 1;
        return sign | (half + round as u16);
    }
    let half = sign | ((e as u16) << 10) | (mant >> 13) as u16;
    // round to nearest even
    let round = (mant >> 12) & 1;
    if round == 1 && ((mant & 0xfff) != 0 || (half & 1) == 1) {
        half + 1
    } else {
        half
    }
}

pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x3ff) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut e = 127 - 15 + 1;
            let mut m = mant;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | ((e as u32) << 23) | ((m & 0x3ff) << 13)
        }
    } else if exp == 0x1f {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

pub fn pack_f16(v: &[f32]) -> Vec<u8> {
    v.iter()
        .flat_map(|x| f32_to_f16(*x).to_le_bytes())
        .collect()
}

pub fn unpack_f16(b: &[u8]) -> Vec<f32> {
    b.as_chunks()
        .0
        .iter()
        .map(|c| f16_to_f32(u16::from_le_bytes(*c)))
        .collect()
}

// ---- when model work may run ----

/// Free bytes on the volume holding `path`.
pub fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` is a valid out pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Whether model work is allowed with `free` bytes of disk (`None` = unknown,
/// which refuses: better to skip embedding than to fill the disk).
pub fn model_work_allowed(free: Option<u64>) -> Result<(), String> {
    match free {
        Some(f) if f >= MIN_FREE_BYTES => Ok(()),
        Some(f) => Err(format!(
            "only {:.1} GiB free; model work needs at least {:.1} GiB",
            f as f64 / 1073741824.0,
            MIN_FREE_BYTES as f64 / 1073741824.0
        )),
        None => Err("cannot tell how much disk is free".to_string()),
    }
}

/// Whether Bolo is recording or transcribing right now, asked of the daemon's
/// own socket. Model work waits while it is, so it never competes with dictation.
pub fn dictation_busy(daemon_socket: &std::path::Path) -> bool {
    matches!(
        daemon_phase(daemon_socket).ok().flatten().as_deref(),
        Some("recording" | "processing")
    )
}

pub fn daemon_phase(daemon_socket: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::{BufRead, BufReader, Write};
    let timeout = Some(std::time::Duration::from_millis(500));
    let mut conn = match std::os::unix::net::UnixStream::connect(daemon_socket) {
        Ok(conn) => conn,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    conn.set_read_timeout(timeout)?;
    conn.set_write_timeout(timeout)?;
    writeln!(conn, "status")?;
    let mut reply = String::new();
    BufReader::new(conn).read_line(&mut reply)?;
    Ok(Some(reply.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centroid_is_the_normalized_sum_and_zeros_without_vectors() {
        let c = centroid(2, [vec![3.0, 0.0], vec![0.0, 4.0]]);
        assert_eq!(c, vec![0.6, 0.8]);
        assert_eq!(centroid(3, Vec::<Vec<f32>>::new()), vec![0.0; 3]);
    }

    #[test]
    fn only_this_machine_is_a_model_host() {
        for ok in [
            "http://127.0.0.1:11434",
            "http://localhost:11434",
            "http://[::1]:11434",
            "http://127.0.0.1",
            "http://localhost:11434/",
        ] {
            assert!(LoopbackUrl::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://api.example.com",
            "http://api.example.com:11434",
            "http://127.0.0.1.evil.example:11434",
            "http://localhost.evil.example",
            "http://user@127.0.0.1:1",
            "http://evil.example/127.0.0.1",
            "http://10.0.0.5:11434",
            "http://0.0.0.0:11434",
            "127.0.0.1:11434",
            "file:///etc/passwd",
            "",
        ] {
            assert!(LoopbackUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hash_vectors_are_unit_length_and_group_similar_text() {
        let e = HashEmbedder::default();
        let a = e.vector("fix the checkout page for the grocery app");
        let b = e.vector("the grocery app checkout page needs a fix");
        let c = e.vector("render satellite imagery tiles for the climate map");
        let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm(&a) - 1.0).abs() < 1e-5);
        assert!(
            dot(&a, &b) > dot(&a, &c) + 0.2,
            "{} vs {}",
            dot(&a, &b),
            dot(&a, &c)
        );
        assert_eq!(e.vector("same text"), e.vector("same text"));
        let empty = e.vector("");
        assert!(
            empty.iter().all(|x| *x == 0.0),
            "no content gives the zero vector"
        );
    }

    #[test]
    fn hash_vectors_tolerate_a_misspelt_word() {
        let e = HashEmbedder::default();
        let a = e.vector("the notification scheduler keeps failing");
        let b = e.vector("the notifcation scheduler keeps failing");
        let c = e.vector("the invoice renderer keeps timing out");
        assert!(dot(&a, &b) > 0.7, "{}", dot(&a, &b));
        assert!(dot(&a, &b) > dot(&a, &c));
    }

    #[test]
    fn f16_round_trips_within_half_precision() {
        for x in [
            0.0f32, 1.0, -1.0, 0.5, 0.123456, -0.98765, 1e-4, 3.5, 100.25,
        ] {
            let back = f16_to_f32(f32_to_f16(x));
            let tol = x.abs() * 1.0e-3 + 1e-4;
            assert!((back - x).abs() <= tol, "{x} -> {back}");
        }
        assert_eq!(f16_to_f32(f32_to_f16(f32::INFINITY)), f32::INFINITY);
        assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
        let v: Vec<f32> = (0..300).map(|i| ((i as f32) * 0.37).sin() / 3.0).collect();
        let packed = pack_f16(&v);
        assert_eq!(packed.len(), 600);
        let un = unpack_f16(&packed);
        for (a, b) in v.iter().zip(&un) {
            assert!((a - b).abs() < 1e-3);
        }
    }

    #[test]
    fn model_work_needs_two_gib_free() {
        let gib = 1024u64 * 1024 * 1024;
        assert!(model_work_allowed(Some(3 * gib)).is_ok());
        assert!(model_work_allowed(Some(2 * gib)).is_ok());
        assert!(model_work_allowed(Some(2 * gib - 1)).is_err());
        assert!(model_work_allowed(Some(gib)).is_err());
        assert!(model_work_allowed(None).is_err());
        let msg = model_work_allowed(Some(gib)).unwrap_err();
        assert!(msg.contains("1.0 GiB free"), "{msg}");
    }

    #[test]
    fn free_bytes_reads_a_real_volume() {
        let f = free_bytes(&std::env::temp_dir()).unwrap();
        assert!(f > 0);
        assert!(free_bytes(std::path::Path::new("/definitely/not/here")).is_none());
    }

    fn serve_once(listener: std::net::TcpListener, reply: String) -> std::thread::JoinHandle<()> {
        use std::io::{Read, Write};
        std::thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = conn.read(&mut buf);
                let _ = conn.write_all(reply.as_bytes());
            }
        })
    }

    #[test]
    fn a_redirect_from_the_model_host_is_never_followed() {
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            for path_is_embed in [true, false] {
                let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                trap.set_nonblocking(true).unwrap();
                let trap_addr = trap.local_addr().unwrap();
                let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let base =
                    LoopbackUrl::parse(&format!("http://{}", host.local_addr().unwrap())).unwrap();
                let server = serve_once(
                    host,
                    format!(
                        "HTTP/1.1 {status}\r\nLocation: http://{trap_addr}/api/embed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                );
                let e = OllamaEmbedder::new(base);
                if path_is_embed {
                    let err = e
                        .embed(&["private prompt text".to_string()], EmbedKind::Document)
                        .unwrap_err();
                    assert!(format!("{err:#}").contains("30"), "{err:#}");
                } else {
                    assert!(!e.available());
                }
                server.join().unwrap();
                assert!(
                    matches!(trap.accept(), Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock),
                    "the redirect target received a request ({status}, embed: {path_is_embed})"
                );
            }
        }
    }

    #[test]
    fn a_missing_daemon_socket_is_not_dictation() {
        assert!(!dictation_busy(std::path::Path::new(
            "/tmp/bolo-no-such-daemon.sock"
        )));
    }
}
