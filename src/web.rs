//! Settings & History app backend: tiny HTTP server inside the daemon, bound to
//! 127.0.0.1 only (single-user, localhost, no auth by design). It answers only
//! its own page: other sites' pages and DNS-rebound hosts are refused (see
//! `request_allowed`), and screenshots come from the sessions dir only. Serves
//! the SuperWhisper-style UI (src/ui/app.html) and a rich JSON/Audio API over
//! the same state the daemon uses.

use crate::config::{Config, PillConfig, PillStyle};
use crate::config_edit::{ConfigDoc, MODELS};
use crate::daemon::{Phase, PipelineMsg, Shared, Toggle};
use crate::saving::Saved;
use crate::stt::{parakeet::SUPPORTED as PARAKEET_SUPPORTED, SttProvider};
use anyhow::Context;
use crossbeam_channel::Sender;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const APP_HTML: &str = include_str!("ui/app.html");
const LIBRARY_HTML: &str = include_str!("ui/library.html");
const LIBRARY_JS: &str = include_str!("ui/library.js");
/// Largest audio upload: a 30-minute 16 kHz mono WAV (the recording cap) is
/// 57.6 MB. A bigger upload gets 413 before its body is read into memory.
const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Largest body of any other request (settings, vocabulary, scratchpad).
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Uploads transcribing at once; each holds its whole file in memory. More
/// get 429 before their body is read.
const MAX_UPLOADS: usize = 2;
/// Requests handled at once, each on its own thread (mic test and enhance
/// block for seconds). More get 429 instead of another thread.
const MAX_IN_FLIGHT: usize = 32;
/// How long the dashboard keeps its last rows.
const HISTORY_ROWS: usize = 100;
const HOTKEY_ACTIONS: [(&str, &str); 3] = [
    ("toggle", "Bolo toggle"),
    ("pause", "Bolo pause"),
    ("insert", "Bolo insert"),
];

pub enum WebResponse {
    Html(String),
    /// A page the dashboard shows in its own frame: only its origin may frame it.
    FramedHtml(String),
    Js(String),
    /// The library process's own JSON answer, passed through with its status.
    Library(u16, Vec<u8>),
    Json(Value),
    /// Not saved: the text was changed since the page has read it (409).
    Changed(crate::saving::Shown),
    Text(String),
    Audio(Vec<u8>),
    Image(Vec<u8>),
    NotFound,
    Forbidden,
    /// Refused before the work started (413 too large, 429 too busy).
    Refused(u16, &'static str),
}

/// One of a limited number of slots, released on drop.
struct Slot(&'static AtomicUsize);

impl Slot {
    fn take(counter: &'static AtomicUsize, limit: usize) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static UPLOADS: AtomicUsize = AtomicUsize::new(0);

fn is_upload(method: &str, url: &str) -> bool {
    method == "POST" && url.split('?').next() == Some("/api/upload-transcribe")
}

/// The most body bytes a request may carry.
fn body_limit(method: &str, url: &str) -> usize {
    if is_upload(method, url) {
        MAX_UPLOAD_BYTES
    } else {
        MAX_BODY_BYTES
    }
}

/// Reads at most `limit` bytes of body; `None` means the body is larger.
fn read_body(
    reader: &mut dyn std::io::Read,
    declared: Option<usize>,
    limit: usize,
) -> Option<Vec<u8>> {
    use std::io::Read;

    if declared.is_some_and(|len| len > limit) {
        return None;
    }
    let mut body = Vec::with_capacity(declared.unwrap_or(0));
    let _ = reader.take(limit as u64 + 1).read_to_end(&mut body);
    (body.len() <= limit).then_some(body)
}

/// Reads and drops whatever body a request still has (a refused one is left
/// unread), through a small buffer. Left unread, the HTTP library drains it
/// with a buffer as large as the rest of the body, which costs the memory the
/// refusal exists to save.
fn discard_body(reader: &mut dyn std::io::Read) {
    let _ = std::io::copy(reader, &mut std::io::sink());
}

fn percent_decode(input: &str) -> String {
    let mut bytes = Vec::new();
    let mut chars = input.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let h1 = chars.next();
            let h2 = chars.next();
            if let (Some(h1), Some(h2)) = (h1, h2) {
                if let Ok(num) = u8::from_str_radix(&format!("{}{}", h1 as char, h2 as char), 16) {
                    bytes.push(num);
                    continue;
                }
            }
        }
        bytes.push(b);
    }
    String::from_utf8_lossy(&bytes).to_string()
}

pub fn serve(
    config_path: PathBuf,
    shared: Arc<Mutex<Shared>>,
    cfg: Config,
    start_tx: Sender<()>,
    pipeline_tx: Sender<PipelineMsg>,
    stt: Arc<dyn SttProvider>,
) {
    let mut port = cfg.ui.port;
    let mut tries = 0;
    let server = loop {
        match tiny_http::Server::http(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_e) if tries < 15 => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                tries += 1;
            }
            Err(e) if port < cfg.ui.port + 5 => {
                eprintln!("[web] port {port} unavailable ({e}); trying {}", port + 1);
                port += 1;
                tries = 0;
            }
            Err(e) => {
                eprintln!("[web] settings app disabled: {e}");
                return;
            }
        }
    };
    let _ = std::fs::create_dir_all(crate::userdata::data_dir());
    let _ = std::fs::write(
        crate::userdata::data_dir().join("port.txt"),
        port.to_string(),
    );
    eprintln!("[web] settings & history dashboard on http://127.0.0.1:{port}");
    for request in server.incoming_requests() {
        let Some(slot) = Slot::take(&IN_FLIGHT, MAX_IN_FLIGHT) else {
            eprintln!(
                "[web] refused {} {}: {MAX_IN_FLIGHT} requests already in flight",
                request.method(),
                request.url()
            );
            let mut request = request;
            discard_body(request.as_reader());
            let (method, url) = (request.method().to_string(), request.url().to_string());
            let _ = request.respond(build_response(
                Ok(WebResponse::Refused(429, "busy: too many requests at once")),
                &method,
                &url,
            ));
            continue;
        };
        let config_path = config_path.clone();
        let shared = Arc::clone(&shared);
        let cfg = cfg.clone();
        let start_tx = start_tx.clone();
        let pipeline_tx = pipeline_tx.clone();
        let stt = Arc::clone(&stt);
        // Thread per request: mic-test and enhance block for seconds.
        std::thread::spawn(move || {
            let _slot = slot;
            handle(
                request,
                port,
                &config_path,
                &shared,
                &cfg,
                &start_tx,
                &pipeline_tx,
                &stt,
            )
        });
    }
}

/// Whether a request comes from the dashboard's own page (or a local tool). The
/// Host must be our own address, which defeats DNS rebinding, and any Origin
/// must be our own, so no other site's page gets an answer. A state-changing
/// request must carry our Origin: browsers always send it on those.
fn request_allowed(method: &str, host: Option<&str>, origin: Option<&str>, port: u16) -> bool {
    let ours = |authority: &str| {
        authority == format!("127.0.0.1:{port}")
            || authority.eq_ignore_ascii_case(&format!("localhost:{port}"))
    };
    if !host.is_some_and(ours) {
        return false;
    }
    match origin {
        Some(origin) => origin.strip_prefix("http://").is_some_and(ours),
        None => method == "GET" || method == "HEAD",
    }
}

#[allow(clippy::too_many_arguments)]
fn handle(
    mut request: tiny_http::Request,
    port: u16,
    config_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    cfg: &Config,
    start_tx: &Sender<()>,
    pipeline_tx: &Sender<PipelineMsg>,
    stt: &Arc<dyn SttProvider>,
) {
    let method = request.method().as_str().to_string();
    let url = request.url().to_string();
    let header = |name: &'static str| {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str().to_string())
    };
    let allowed = request_allowed(
        &method,
        header("Host").as_deref(),
        header("Origin").as_deref(),
        port,
    );

    let upload = is_upload(&method, &url);
    let upload_slot = upload.then(|| Slot::take(&UPLOADS, MAX_UPLOADS));
    let result = if !allowed {
        eprintln!("[web] refused {method} {url}: not from the dashboard's own origin");
        Ok(WebResponse::Forbidden)
    } else if matches!(upload_slot, Some(None)) {
        eprintln!("[web] refused {method} {url}: {MAX_UPLOADS} uploads already transcribing");
        Ok(WebResponse::Refused(
            429,
            "busy: other uploads are still transcribing, try again shortly",
        ))
    } else {
        let limit = body_limit(&method, &url);
        let declared = request.body_length();
        match read_body(request.as_reader(), declared, limit) {
            None => {
                eprintln!(
                    "[web] refused {method} {url}: body over {limit} bytes (declared {declared:?})"
                );
                Ok(WebResponse::Refused(
                    413,
                    if upload {
                        "too large: audio uploads are limited to 64 MB (30 minutes of 16 kHz mono)"
                    } else {
                        "too large"
                    },
                ))
            }
            Some(body_bytes) => {
                // An upload is audio, never text: no lossy text copy of it.
                let body_str = if upload {
                    Cow::Borrowed("")
                } else {
                    String::from_utf8_lossy(&body_bytes)
                };
                route(
                    &method,
                    &url,
                    &body_str,
                    &body_bytes,
                    config_path,
                    shared,
                    cfg,
                    start_tx,
                    pipeline_tx,
                    stt,
                )
            }
        }
    };
    drop(upload_slot);
    discard_body(request.as_reader());

    let _ = request.respond(build_response(result, &method, &url));
}

/// The HTTP response for a route's answer, with the headers every response
/// carries.
fn build_response(
    result: anyhow::Result<WebResponse>,
    method: &str,
    url: &str,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let (frame_options, frame_ancestors) = match result {
        Ok(WebResponse::FramedHtml(_)) => ("SAMEORIGIN", "frame-ancestors 'self'"),
        _ => ("DENY", "frame-ancestors 'none'"),
    };
    let response = match result {
        Ok(WebResponse::Html(html) | WebResponse::FramedHtml(html)) => {
            tiny_http::Response::from_string(html)
                .with_header(
                    tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                        .unwrap(),
                )
                .with_header(
                    tiny_http::Header::from_bytes(
                        "Cache-Control",
                        "no-store, no-cache, must-revalidate",
                    )
                    .unwrap(),
                )
                .with_header(tiny_http::Header::from_bytes("Pragma", "no-cache").unwrap())
        }
        Ok(WebResponse::Js(js)) => tiny_http::Response::from_string(js)
            .with_header(
                tiny_http::Header::from_bytes("Content-Type", "text/javascript; charset=utf-8")
                    .unwrap(),
            )
            .with_header(
                tiny_http::Header::from_bytes(
                    "Cache-Control",
                    "no-store, no-cache, must-revalidate",
                )
                .unwrap(),
            ),
        Ok(WebResponse::Library(status, body)) => tiny_http::Response::from_data(body)
            .with_status_code(status)
            .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap())
            .with_header(
                tiny_http::Header::from_bytes(
                    "Cache-Control",
                    "no-store, no-cache, must-revalidate",
                )
                .unwrap(),
            ),
        Ok(WebResponse::Json(v)) => json_response(200, &v),
        Ok(WebResponse::Changed(now)) => json_response(
            409,
            &json!({
                "error": "changed in another window",
                "text": now.text,
                "version": now.version,
            }),
        ),
        Ok(WebResponse::Text(t)) => tiny_http::Response::from_string(t)
            .with_header(
                tiny_http::Header::from_bytes("Content-Type", "text/plain; charset=utf-8").unwrap(),
            )
            .with_header(
                tiny_http::Header::from_bytes(
                    "Cache-Control",
                    "no-store, no-cache, must-revalidate",
                )
                .unwrap(),
            )
            .with_header(tiny_http::Header::from_bytes("Pragma", "no-cache").unwrap()),
        Ok(WebResponse::Audio(bytes)) => {
            let len = bytes.len();
            tiny_http::Response::from_data(bytes)
                .with_header(tiny_http::Header::from_bytes("Content-Type", "audio/wav").unwrap())
                .with_header(
                    tiny_http::Header::from_bytes("Content-Length", len.to_string()).unwrap(),
                )
                .with_header(tiny_http::Header::from_bytes("Accept-Ranges", "bytes").unwrap())
                // A recording is private: no browser or proxy keeps a copy.
                .with_header(tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap())
        }
        Ok(WebResponse::Image(bytes)) => {
            let len = bytes.len();
            tiny_http::Response::from_data(bytes)
                .with_header(tiny_http::Header::from_bytes("Content-Type", "image/png").unwrap())
                .with_header(
                    tiny_http::Header::from_bytes("Content-Length", len.to_string()).unwrap(),
                )
                // A screenshot is private: no browser or proxy keeps a copy.
                .with_header(tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap())
        }
        Ok(WebResponse::NotFound) => {
            tiny_http::Response::from_string("not found").with_status_code(404)
        }
        Ok(WebResponse::Forbidden) => {
            tiny_http::Response::from_string("forbidden").with_status_code(403)
        }
        Ok(WebResponse::Refused(status, why)) => refusal(status, why),
        Err(e) => {
            eprintln!("[web] {method} {url} failed: {e:#}");
            tiny_http::Response::from_string(format!("{e:#}")).with_status_code(500)
        }
    };
    // Other sites' pages may not even embed these (an <img> or <audio> leaks
    // sizes and durations without reading the bytes), and no other site may
    // frame the dashboard to trick a click on its buttons.
    response
        .with_header(
            tiny_http::Header::from_bytes("Cross-Origin-Resource-Policy", "same-origin").unwrap(),
        )
        .with_header(tiny_http::Header::from_bytes("X-Frame-Options", frame_options).unwrap())
        .with_header(
            tiny_http::Header::from_bytes("Content-Security-Policy", frame_ancestors).unwrap(),
        )
}

fn json_response(status: u16, value: &Value) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_string(value.to_string())
        .with_status_code(status)
        .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap())
        .with_header(
            tiny_http::Header::from_bytes("Cache-Control", "no-store, no-cache, must-revalidate")
                .unwrap(),
        )
        .with_header(tiny_http::Header::from_bytes("Pragma", "no-cache").unwrap())
}

fn refusal(status: u16, why: &str) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let response = tiny_http::Response::from_string(why).with_status_code(status);
    if status == 429 {
        response.with_header(tiny_http::Header::from_bytes("Retry-After", "1").unwrap())
    } else {
        response
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn route(
    method: &str,
    url: &str,
    body: &str,
    body_bytes: &[u8],
    config_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    cfg: &Config,
    start_tx: &Sender<()>,
    pipeline_tx: &Sender<PipelineMsg>,
    stt: &Arc<dyn SttProvider>,
) -> anyhow::Result<WebResponse> {
    let (clean_path, query_str) = url.split_once('?').unwrap_or((url, ""));
    if (method == "GET" || method == "HEAD") && (clean_path == "/" || clean_path == "/index.html") {
        return Ok(WebResponse::Html(APP_HTML.to_string()));
    }
    if (method == "GET" || method == "HEAD") && clean_path == "/library" {
        return Ok(WebResponse::FramedHtml(LIBRARY_HTML.to_string()));
    }
    if (method == "GET" || method == "HEAD") && clean_path == "/library.js" {
        return Ok(WebResponse::Js(LIBRARY_JS.to_string()));
    }
    if let Some(rest) = clean_path.strip_prefix("/api/library/") {
        return Ok(library_forward(
            method,
            rest,
            query_str,
            body_bytes,
            config_path,
            cfg,
        ));
    }
    if method == "GET" && clean_path == "/api/state" {
        return Ok(WebResponse::Json(state(config_path, shared, &**stt)?));
    }
    if method == "GET" && clean_path == "/api/poll" {
        let client_rev = query_str
            .split('&')
            .find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == "history_rev").then(|| percent_decode(v))
            })
            .unwrap_or_default();
        return Ok(WebResponse::Json(poll(
            config_path,
            shared,
            &**stt,
            &client_rev,
        )?));
    }
    if (method == "GET" || method == "HEAD") && clean_path.starts_with("/api/audio") {
        let id = if !query_str.is_empty() {
            query_str.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "id" || k == "file" {
                    Some(v.to_string())
                } else {
                    None
                }
            })
        } else {
            clean_path
                .strip_prefix("/api/audio/")
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        if let Some(id) = id {
            if let Some(bytes) = crate::userdata::read_recording_wav(&id) {
                return Ok(WebResponse::Audio(bytes));
            }
        }
        return Ok(WebResponse::NotFound);
    }
    if (method == "GET" || method == "HEAD") && clean_path.starts_with("/api/image") {
        let img_path = if !query_str.is_empty() {
            query_str.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "path" || k == "file" {
                    Some(v.to_string())
                } else {
                    None
                }
            })
        } else {
            clean_path
                .strip_prefix("/api/image/")
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        if let Some(path) =
            img_path.and_then(|raw| session_image(&crate::userdata::sessions_dir(), &raw))
        {
            if let Ok(bytes) = std::fs::read(&path) {
                return Ok(WebResponse::Image(bytes));
            }
        }
        return Ok(WebResponse::NotFound);
    }
    if method == "DELETE" && clean_path.starts_with("/api/history") {
        let param = |key: &str| {
            query_str.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == key).then(|| percent_decode(v))
            })
        };
        let id = param("id").or_else(|| {
            clean_path
                .strip_prefix("/api/history/")
                .filter(|s| !s.is_empty())
                .map(percent_decode)
        });
        if let Some(id) = id {
            let ts = param("ts").map(|ts| ts.parse::<u64>()).transpose()?;
            let text = param("text");
            let deleted = crate::userdata::delete_history_item(&id, ts, text.as_deref())?;
            return Ok(WebResponse::Json(json!({ "ok": true, "deleted": deleted })));
        } else {
            crate::userdata::clear_history()?;
            return Ok(WebResponse::Json(json!({ "ok": true, "cleared": true })));
        }
    }
    if method == "POST" && clean_path == "/api/toggle" {
        let status = match crate::daemon::toggle(shared, start_tx, pipeline_tx, cfg)? {
            Toggle::Started | Toggle::Debounced => "recording",
            Toggle::Stopping => "stopping",
            Toggle::Finishing | Toggle::Busy => "processing",
        };
        return Ok(WebResponse::Json(json!({ "ok": true, "phase": status })));
    }
    if method == "POST" && clean_path == "/api/upload-transcribe" {
        anyhow::ensure!(!body_bytes.is_empty(), "empty audio file");
        let active_app = crate::vocab::detect_frontmost_app();
        // One thread, not a worker per core, for each upload.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let transcript = runtime.block_on(crate::stt::transcribe_speech(&**stt, body_bytes))?;
        let text = transcript
            .map(|t| t.text.trim().to_string())
            .unwrap_or_default();
        if !text.is_empty() {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let audio_id = format!("upload_{now_ms}");
            crate::userdata::save_recording_wav(&audio_id, body_bytes)
                .with_context(|| format!("could not save the recording {audio_id}"))?;
            crate::userdata::save_history(crate::userdata::HistoryRecord {
                id: None,
                kind: "uploaded",
                text: &text,
                audio_id: Some(&audio_id),
                duration_s: None,
                images: None,
                context: crate::userdata::HistoryContext::from_app(active_app.as_ref()),
            })
            .context("could not save to History")?;
        }
        return Ok(WebResponse::Json(json!({ "ok": true, "text": text })));
    }
    if method == "POST" && clean_path == "/api/config" {
        let changes: Value = serde_json::from_str(body).context("bad JSON body")?;
        // Checked before anything is written, so a bad value saves nothing.
        let style = match changes["pill_style"].as_str() {
            Some(name) => Some(PillStyle::parse(name).with_context(|| {
                format!("unknown pill style {name:?} (small, large or hidden)")
            })?),
            None => None,
        };
        let pill = crate::pill::Change {
            style,
            show_when_idle: changes["pill_show_when_idle"].as_bool(),
            live_words: changes["pill_live_words"].as_bool(),
        };
        for name in ["model", "enhance_model"] {
            anyhow::ensure!(
                changes[name].as_str() != Some(""),
                "no {} was chosen",
                name.replace('_', " ")
            );
        }
        anyhow::ensure!(
            PARAKEET_SUPPORTED || changes["provider"].as_str() != Some("parakeet"),
            "Parakeet is only for Macs with Apple silicon"
        );
        let saving = crate::saving::lock();
        let mut doc = ConfigDoc::load(config_path)?;
        let mut openrouter_key = None;
        if let Some(v) = changes["provider"].as_str() {
            doc.set(&["stt", "provider"], v.into());
        }
        if let Some(v) = changes["model"].as_str() {
            doc.set(&["stt", "whisper", "model"], v.into());
        }
        if let Some(v) = changes["sounds"].as_bool() {
            doc.set(&["daemon", "sounds"], v.into());
        }
        if let Some(v) = changes["notifications"].as_bool() {
            doc.set(&["daemon", "notifications"], v.into());
        }
        if let Some(v) = changes["auto_endpoint"].as_bool() {
            doc.set(&["vad", "auto_endpoint"], v.into());
        }
        if let Some(v) = changes["method"].as_str() {
            doc.set(&["inject", "method"], v.into());
        }
        if let Some(v) = changes["max_utterance_ms"].as_i64() {
            doc.set(&["vad", "max_utterance_ms"], v.into());
        }
        if let Some(v) = changes["enhance_model"].as_str() {
            doc.set(&["enhance", "model"], v.into());
        }
        if let Some(v) = changes["smart_code"].as_bool() {
            doc.set(&["formatting", "smart_code"], v.into());
        }
        if let Some(v) = changes["paragraphs"].as_bool() {
            doc.set(&["formatting", "paragraphs"], v.into());
        }
        if let Some(v) = changes["list_cues"].as_bool() {
            doc.set(&["formatting", "list_cues"], v.into());
        }
        if let Some(v) = changes["jev_enabled"].as_bool() {
            doc.set(&["formatting", "jev", "enabled"], v.into());
        }
        if let Some(v) = changes["jev_model"].as_str() {
            doc.set(&["formatting", "jev", "model"], v.into());
        }
        if let Some(v) = changes["jev_timeout_ms"].as_i64() {
            doc.set(&["formatting", "jev", "timeout_ms"], v.into());
        }
        if let Some(v) = changes["openrouter_api_key"]
            .as_str()
            .or_else(|| changes["jev_api_key"].as_str())
        {
            let key = v.trim();
            if !key.is_empty() {
                let provider = crate::jev::JevProvider::for_key(key);
                if provider == crate::jev::JevProvider::OpenRouter {
                    openrouter_key = Some(key);
                }
                let provider_name = match provider {
                    crate::jev::JevProvider::TypeSafe => "typesafe",
                    crate::jev::JevProvider::OpenRouter => "openrouter",
                };
                doc.set(&["formatting", "jev", "provider"], provider_name.into());
                doc.set(&["formatting", "jev", "api_key"], key.into());
            }
        }
        // The keys have their own files: written only once the rest is sure to
        // be accepted.
        doc.check()?;
        let groq_key = changes["groq_api_key"].as_str().map(str::trim);
        if let Some(key) = groq_key.filter(|key| !key.is_empty()) {
            crate::userdata::save_groq_api_key(key).context("cannot save the Groq key")?;
        }
        if let Some(key) = openrouter_key {
            crate::userdata::save_openrouter_api_key(key)
                .context("cannot save the OpenRouter key")?;
        }
        doc.save()?;
        drop(saving);
        // The pill applies live (the supervisor and the helper follow the event
        // stream), so it is saved after the rest and needs no restart.
        if pill.style.is_some() || pill.show_when_idle.is_some() || pill.live_words.is_some() {
            let events = shared.lock().unwrap().events.clone();
            crate::pill::save_settings(config_path, &events, &pill)?;
        }
        // Sounds on/off applies at once, like the pill's settings.
        if changes.get("sounds").is_some() {
            if let Ok(saved) = Config::load(config_path) {
                crate::sound::configure(&saved.daemon);
            }
        }
        // Whisper is loaded beside Parakeet, so going back to it is too.
        let back = stt
            .parakeet()
            .filter(|_| changes["provider"].as_str() == Some("whisper"));
        if let Some(parakeet) = back {
            parakeet.turn_off();
        }
        let live = |name: &String| {
            name.starts_with("pill_") || name == "sounds" || name == "provider" && back.is_some()
        };
        let only_live = changes
            .as_object()
            .is_some_and(|keys| keys.keys().all(live));
        eprintln!("[web] config saved");
        return Ok(WebResponse::Json(
            json!({ "ok": true, "needs_restart": !only_live }),
        ));
    }
    if method == "POST" && clean_path == "/api/restart" {
        // Reply first; the restart tears this process down.
        let config_path = config_path.to_path_buf();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            #[cfg(target_os = "linux")]
            crate::inject::give_back::give_back_now();
            let managed = std::process::Command::new("systemctl")
                .args(["--user", "restart", "bolo.service"])
                .status()
                .is_ok_and(|s| s.success());
            if !managed {
                // Fallback: launch a fresh daemon and exit this one.
                match crate::spawn_background_daemon(&config_path) {
                    Ok(()) => crate::daemon::end_process(),
                    Err(e) => eprintln!("[daemon] restart failed: {e:#}"),
                }
            }
        });
        return Ok(WebResponse::Json(json!({ "ok": true })));
    }
    let document = match clean_path {
        "/api/vocab" => Some(crate::userdata::vocabulary_file()),
        "/api/enhance-prompt" => Some(crate::userdata::enhance_prompt_file()),
        "/api/scratchpad" => Some(crate::userdata::scratchpad()),
        _ => None,
    };
    if let Some(document) = document {
        return match method {
            "GET" => Ok(WebResponse::Text(document.read().text)),
            "PUT" => {
                let read = query_str
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("version="))
                    .unwrap_or_default();
                Ok(match document.save(read, body)? {
                    Saved::Yes(version) => {
                        WebResponse::Json(json!({ "ok": true, "version": version }))
                    }
                    Saved::Changed(now) => WebResponse::Changed(now),
                })
            }
            _ => Ok(WebResponse::NotFound),
        };
    }
    if method == "POST" && clean_path == "/api/enhance" {
        anyhow::ensure!(!body.trim().is_empty(), "nothing to enhance");
        let active_app = crate::vocab::detect_frontmost_app();
        let runtime = tokio::runtime::Runtime::new()?;
        let enhanced = runtime.block_on(crate::enhance::enhance(&cfg.enhance, body))?;
        crate::userdata::save_history(crate::userdata::HistoryRecord {
            id: None,
            kind: "enhanced",
            text: &enhanced,
            audio_id: None,
            duration_s: None,
            images: None,
            context: crate::userdata::HistoryContext::from_app(active_app.as_ref()),
        })
        .context("could not save to History")?;
        shared.lock().unwrap().last_text = Some(enhanced.clone());
        return Ok(WebResponse::Json(json!({ "text": enhanced })));
    }
    if method == "POST" && clean_path == "/api/hotkeys" {
        let keys: Value = serde_json::from_str(body).context("bad JSON body")?;
        let get = |k: &str| -> anyhow::Result<String> {
            let v = keys[k].as_str().context("missing hotkey")?.trim();
            anyhow::ensure!(
                !v.is_empty() && v.chars().all(|c| c.is_ascii_graphic()),
                "invalid binding {v:?}"
            );
            Ok(v.to_string())
        };
        let script = script_path("install-hotkey.sh")?;
        let status = std::process::Command::new("bash")
            .arg(script)
            .args([get("toggle")?, get("pause")?, get("insert")?])
            .status()?;
        anyhow::ensure!(status.success(), "install-hotkey.sh failed");
        return Ok(WebResponse::Json(json!({ "ok": true })));
    }
    if method == "POST" && clean_path == "/api/mic-test" {
        let fresh = Config::load(config_path)?;
        let phase = shared.lock().unwrap().phase;
        anyhow::ensure!(
            phase == Phase::Idle,
            "daemon is {} — finish the dictation first",
            phase.as_str()
        );
        let (text, audio_id) = crate::mictest::run(&fresh)?;
        return Ok(WebResponse::Json(
            json!({ "text": text, "audio_id": audio_id }),
        ));
    }
    Ok(WebResponse::NotFound)
}

/// The screenshot a percent-encoded `path` names, if it is a regular file inside
/// the sessions directory once symlinks and `..` are resolved. Everything else
/// on disk is refused.
/// What the daemon says about the library. The daemon never opens the library's
/// store or runs a model: it forwards bytes to the library's own process over a
/// 0600 Unix socket, with a short timeout, so a library fault cannot reach
/// dictation. Only the routes the library defines are forwarded, GET and POST.
fn library_forward(
    method: &str,
    rest: &str,
    query: &str,
    body: &[u8],
    config_path: &Path,
    cfg: &Config,
) -> WebResponse {
    use crate::library::{client, Paths};
    let reply = |status: u16, v: Value| WebResponse::Library(status, v.to_string().into_bytes());
    let name_ok = !rest.is_empty()
        && rest.len() <= 100
        && !rest.contains("..")
        && !rest.contains("//")
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'));
    let query_ok = query.len() <= 2000
        && query
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~%+=&:*,".contains(&b));
    if !name_ok || !query_ok {
        return reply(400, json!({ "error": "bad library path" }));
    }
    if method != "GET" && method != "POST" {
        return reply(405, json!({ "error": "method not allowed" }));
    }
    if !cfg.library.enabled {
        return reply(503, json!({ "state": "disabled" }));
    }
    let sock = Paths::from_config(&cfg.library).socket();
    if method == "POST" && rest == "start" {
        let started = client::request(&sock, "GET", "/status", b"", client::FORWARD_TIMEOUT)
            .is_ok()
            || client::start_process(config_path);
        return reply(200, json!({ "started": started }));
    }
    // Syncing and measuring read the whole history, so they get longer than a click.
    let timeout = if rest == "sync" || rest == "eval" {
        std::time::Duration::from_secs(30)
    } else {
        client::FORWARD_TIMEOUT
    };
    let target = if query.is_empty() {
        format!("/{rest}")
    } else {
        format!("/{rest}?{query}")
    };
    match client::request(&sock, method, &target, body, timeout) {
        Ok((status, bytes)) => WebResponse::Library(status, bytes),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            // Not running: start it on the first request; the page retries.
            client::start_process(config_path);
            reply(503, json!({ "state": "starting" }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            reply(413, json!({ "error": e.to_string() }))
        }
        Err(_) => reply(503, json!({ "state": "unavailable" })),
    }
}

fn session_image(sessions_dir: &Path, raw_path: &str) -> Option<PathBuf> {
    let root = sessions_dir.canonicalize().ok()?;
    let path = Path::new(&percent_decode(raw_path)).canonicalize().ok()?;
    (path.starts_with(&root) && path.is_file()).then_some(path)
}

/// scripts/ lives next to the repo the binary was built in (target/release/..).
fn script_path(name: &str) -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let path = exe
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(|repo| repo.join("scripts").join(name))
        .filter(|p| p.exists())
        .with_context(|| format!("scripts/{name} not found near {}", exe.display()))?;
    Ok(path)
}

fn read_hotkeys() -> Value {
    const SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
    const BASE: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings";
    let mut out = serde_json::Map::new();
    for i in 0..10 {
        let slot = format!("{BASE}/custom{i}/");
        let get = |key: &str| -> Option<String> {
            let o = std::process::Command::new("gsettings")
                .args(["get", &format!("{SCHEMA}.custom-keybinding:{slot}"), key])
                .output()
                .ok()?;
            let s = String::from_utf8_lossy(&o.stdout)
                .trim()
                .trim_matches('\'')
                .to_string();
            (!s.is_empty()).then_some(s)
        };
        if let Some(name) = get("name") {
            for (action, slot_name) in HOTKEY_ACTIONS {
                if name == slot_name {
                    if let Some(binding) = get("binding") {
                        out.insert(action.to_string(), Value::String(binding));
                    }
                }
            }
        }
    }
    Value::Object(out)
}

fn permission_problems(doc: &ConfigDoc) -> Vec<String> {
    crate::hotkey::permission_problems(doc.bool_at(&["vision", "enabled"], true))
}

/// How far Parakeet is, if it is the engine in use.
fn engine_note(stt: &dyn SttProvider) -> Value {
    json!(stt.parakeet().map(|parakeet| parakeet.note()))
}

/// What the open dashboard asks for every second: status, what other windows,
/// the pill's own menu and System Settings can change, and history only when
/// it changed.
fn poll(
    config_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    stt: &dyn SttProvider,
    client_rev: &str,
) -> anyhow::Result<Value> {
    let doc = ConfigDoc::load(config_path)?;
    let status = shared.lock().unwrap().phase.as_str().to_string();
    let (history_rev, history) = crate::userdata::history_since(client_rev, HISTORY_ROWS);
    let mut out = json!({
        "status": status,
        "engine_note": engine_note(stt),
        "pill_style": doc.str_at(&["pill", "style"], PillConfig::default().style.as_str()),
        "pill_show_when_idle": doc.bool_at(&["pill", "show_when_idle"], true),
        "pill_live_words": doc.bool_at(&["pill", "live_words"], true),
        "permission_problems": permission_problems(&doc),
        "scratchpad_version": crate::userdata::scratchpad().read().version,
        "history_rev": history_rev,
    });
    if let Some(history) = history {
        out["history"] = Value::Array(history);
    }
    Ok(out)
}

fn state(
    config_path: &Path,
    shared: &Arc<Mutex<Shared>>,
    stt: &dyn SttProvider,
) -> anyhow::Result<Value> {
    // Read before the rows, so a write in between shows up on the next poll.
    let history_rev = crate::userdata::history_rev();
    let doc = ConfigDoc::load(config_path)?;
    let status = shared.lock().unwrap().phase.as_str().to_string();
    let vocab = crate::userdata::vocabulary_file().read();
    let enhance_prompt = crate::userdata::enhance_prompt_file().read();
    let scratchpad = crate::userdata::scratchpad().read();
    let st = crate::format::stats();
    let jev_stats = json!({
        "dictations": st.dictations,
        "local_only": st.local_only,
        "calls": st.calls,
        "fallbacks": st.fallbacks,
        "avg_latency_ms": st.total_latency_ms.checked_div(st.calls),
    });
    let jev_target = Config::load(config_path)
        .ok()
        .and_then(|c| c.formatting.jev.resolve());
    Ok(json!({
        "status": status,
        "engine_note": engine_note(stt),
        "provider": doc.str_at(&["stt", "provider"], "groq"),
        "model": doc.str_at(&["stt", "whisper", "model"], "small.en"),
        "sounds": doc.bool_at(&["daemon", "sounds"], true),
        "notifications": doc.bool_at(&["daemon", "notifications"], true),
        "auto_endpoint": doc.bool_at(&["vad", "auto_endpoint"], false),
        "method": doc.str_at(&["inject", "method"], "paste"),
        "max_len": doc.int_at(&["vad", "max_utterance_ms"], 1_800_000),
        "hotkeys": read_hotkeys(),
        "vocab": vocab.text.lines().collect::<Vec<_>>(),
        "enhance_prompt": enhance_prompt.text,
        // A save names the version it read, by the name of its route.
        "versions": {
            "vocab": vocab.version,
            "enhance-prompt": enhance_prompt.version,
            "scratchpad": scratchpad.version,
        },
        "enhance_model": doc.str_at(&["enhance", "model"], "llama-3.3-70b-versatile"),
        "has_groq_api_key": crate::enhance::get_groq_api_key().is_ok(),
        "smart_code": doc.bool_at(&["formatting", "smart_code"], true),
        "jev_enabled": doc.bool_at(&["formatting", "jev", "enabled"], true),
        "jev_model": jev_target.as_ref().map_or("jev-latest", |t| t.model.as_str()),
        "jev_provider": jev_target.as_ref().map(|t| t.provider),
        "paragraphs": doc.bool_at(&["formatting", "paragraphs"], true),
        "list_cues": doc.bool_at(&["formatting", "list_cues"], true),
        "pill_style": doc.str_at(&["pill", "style"], PillConfig::default().style.as_str()),
        "pill_show_when_idle": doc.bool_at(&["pill", "show_when_idle"], true),
        "pill_live_words": doc.bool_at(&["pill", "live_words"], true),
        "parakeet_supported": PARAKEET_SUPPORTED,
        // Only macOS has a pill renderer so far.
        "pill_supported": cfg!(target_os = "macos"),
        "permission_problems": permission_problems(&doc),
        "jev_timeout_ms": doc.int_at(
            &["formatting", "jev", "timeout_ms"],
            crate::jev::DEFAULT_TIMEOUT_MS as i64,
        ),
        "jev_stats": jev_stats,
        "has_jev_api_key": jev_target.is_some(),
        // Kept for older dashboard builds that still read this name.
        "has_openrouter_api_key": jev_target.is_some(),
        "scratchpad": scratchpad.text,
        "history": crate::userdata::read_history(HISTORY_ROWS),
        "history_rev": history_rev,
        "models": MODELS.iter().map(|(m, s)| json!({ "name": m, "speed": s })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stt::Transcript;
    use crossbeam_channel::unbounded;

    struct DummyStt;
    #[async_trait::async_trait]
    impl SttProvider for DummyStt {
        async fn transcribe(&self, _wav_bytes: &[u8]) -> anyhow::Result<Transcript> {
            Ok(Transcript {
                text: "test".to_string(),
                raw_json: "{}".to_string(),
                latency_ms: 0,
                skipped_audio: false,
                may_lack_words: false,
            })
        }
    }

    fn header(
        response: &tiny_http::Response<std::io::Cursor<Vec<u8>>>,
        name: &'static str,
    ) -> Vec<String> {
        response
            .headers()
            .iter()
            .filter(|h| h.field.equiv(name))
            .map(|h| h.value.as_str().to_string())
            .collect()
    }

    #[test]
    fn private_media_is_never_cached() {
        for media in [
            WebResponse::Audio(b"RIFF".to_vec()),
            WebResponse::Image(b"PNG".to_vec()),
        ] {
            let response = build_response(Ok(media), "GET", "/api/media");
            assert_eq!(header(&response, "Cache-Control"), ["no-store"]);
        }
    }

    #[test]
    fn no_page_may_frame_the_dashboard() {
        let answers = [
            Ok(WebResponse::Html("<html></html>".into())),
            Ok(WebResponse::Js(String::new())),
            Ok(WebResponse::Library(200, Vec::new())),
            Ok(WebResponse::Json(json!({}))),
            Ok(WebResponse::Text(String::new())),
            Ok(WebResponse::Audio(Vec::new())),
            Ok(WebResponse::Image(Vec::new())),
            Ok(WebResponse::NotFound),
            Ok(WebResponse::Forbidden),
            Ok(WebResponse::Refused(429, "busy")),
            Err(anyhow::anyhow!("broken")),
        ];
        for answer in answers {
            let response = build_response(answer, "GET", "/");
            assert_eq!(header(&response, "X-Frame-Options"), ["DENY"]);
            assert_eq!(
                header(&response, "Content-Security-Policy"),
                ["frame-ancestors 'none'"]
            );
        }
    }

    #[test]
    fn only_the_dashboard_may_frame_the_library_page() {
        let port = spawn_dashboard(scratch_config("framing"));
        let framing = |path: &str| {
            let (head, _) = lib_get(port, path);
            assert!(head.starts_with("HTTP/1.1 "), "{head}");
            let lines: Vec<String> = head.lines().map(str::to_ascii_lowercase).collect();
            let value = |name: &str| -> Vec<String> {
                lines
                    .iter()
                    .filter_map(|l| l.strip_prefix(name))
                    .map(|v| v.trim().to_string())
                    .collect()
            };
            (value("x-frame-options:"), value("content-security-policy:"))
        };
        assert_eq!(
            framing("/library"),
            (
                vec!["sameorigin".into()],
                vec!["frame-ancestors 'self'".into()]
            )
        );
        for path in ["/", "/index.html", "/library.js", "/nothing-here"] {
            assert_eq!(
                framing(path),
                (vec!["deny".into()], vec!["frame-ancestors 'none'".into()]),
                "{path}"
            );
        }
    }

    #[test]
    fn a_body_over_its_limit_is_refused_without_reading_it_all() {
        let body = vec![7u8; 10];
        assert_eq!(read_body(&mut &body[..], Some(10), 10), Some(body.clone()));
        // Declared too large: nothing is read.
        let mut reader = &body[..];
        assert_eq!(read_body(&mut reader, Some(11), 10), None);
        assert_eq!(reader.len(), 10);
        // No length (chunked): reading stops one byte past the limit.
        let mut reader = &body[..];
        assert_eq!(read_body(&mut reader, None, 4), None);
        assert_eq!(reader.len(), 5);
        assert_eq!(read_body(&mut &body[..], None, 10), Some(body));
    }

    #[test]
    fn uploads_get_the_recording_cap_and_other_requests_a_small_one() {
        assert_eq!(
            body_limit("POST", "/api/upload-transcribe"),
            MAX_UPLOAD_BYTES
        );
        assert_eq!(
            body_limit("POST", "/api/upload-transcribe?x=1"),
            MAX_UPLOAD_BYTES
        );
        assert_eq!(body_limit("PUT", "/api/scratchpad"), MAX_BODY_BYTES);
        // A 30-minute recording at the pipeline rate fits.
        const { assert!(1_800 * 16_000 * 2 + 44 <= MAX_UPLOAD_BYTES) };
    }

    #[test]
    fn slots_run_out_and_come_back() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let a = Slot::take(&COUNT, 2).unwrap();
        let b = Slot::take(&COUNT, 2).unwrap();
        assert!(Slot::take(&COUNT, 2).is_none());
        drop(a);
        let c = Slot::take(&COUNT, 2).unwrap();
        drop((b, c));
        assert_eq!(COUNT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_web_toggle_initializes_vision_session() {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        cfg.vision.enabled = true;

        let res = route(
            "POST",
            "/api/toggle",
            "",
            &[],
            Path::new("config.toml"),
            &shared,
            &cfg,
            &start_tx,
            &pipeline_tx,
            &stt,
        )
        .unwrap();

        assert!(matches!(res, WebResponse::Json(_)));
        let s = shared.lock().unwrap();
        assert_eq!(s.phase, Phase::Recording);
        assert!(
            s.vision_detector.is_some(),
            "Vision detector should be initialized on toggle"
        );
        assert!(
            s.vision_session_dir.is_some(),
            "Vision session dir should be initialized on toggle"
        );
    }

    #[test]
    fn test_web_toggle_disabled_vision() {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        cfg.vision.enabled = false;

        let res = route(
            "POST",
            "/api/toggle",
            "",
            &[],
            Path::new("config.toml"),
            &shared,
            &cfg,
            &start_tx,
            &pipeline_tx,
            &stt,
        )
        .unwrap();

        assert!(matches!(res, WebResponse::Json(_)));
        let s = shared.lock().unwrap();
        assert_eq!(s.phase, Phase::Recording);
        assert!(
            s.vision_detector.is_none(),
            "Vision detector must not be initialized when disabled"
        );
        assert!(
            s.vision_session_dir.is_none(),
            "Vision session dir must not be initialized when disabled"
        );
    }

    #[test]
    fn test_web_toggle_is_debounced_like_the_hotkey() {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let (control_tx, control_rx) = unbounded();
        let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        cfg.vision.enabled = false;
        {
            let mut s = shared.lock().unwrap();
            s.set_phase(Phase::Recording);
            s.toggle_t0 = Some(std::time::Instant::now());
            s.control_tx = Some(control_tx);
        }
        let post_toggle = || {
            route(
                "POST",
                "/api/toggle",
                "",
                &[],
                Path::new("config.toml"),
                &shared,
                &cfg,
                &start_tx,
                &pipeline_tx,
                &stt,
            )
            .unwrap()
        };

        // Within 800 ms of the start a second toggle is an accidental double tap.
        post_toggle();
        assert!(control_rx.try_recv().is_err());

        shared.lock().unwrap().toggle_t0 =
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1));
        match post_toggle() {
            WebResponse::Json(v) => assert_eq!(v["phase"], "stopping"),
            _ => panic!("expected json"),
        }
        assert!(matches!(
            control_rx.try_recv(),
            Ok(crate::vad::Control::ForceStop)
        ));
    }

    /// A fresh directory for one test, outside the real data dir.
    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bolo-web-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_upload_whose_recording_cannot_be_saved_is_an_error() {
        const CHILD: &str = "BOLO_TEST_WEB_UPLOAD";
        if std::env::var_os(CHILD).is_some() {
            let (start_tx, _start_rx) = unbounded();
            let (pipeline_tx, _pipeline_rx) = unbounded();
            let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
            let shared = Arc::new(Mutex::new(Shared::default()));
            let cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
            let wav = crate::stt::groq::encode_wav_bytes(&[0i16; 1600]).unwrap();
            let res = route(
                "POST",
                "/api/upload-transcribe",
                "",
                &wav,
                Path::new("config.toml"),
                &shared,
                &cfg,
                &start_tx,
                &pipeline_tx,
                &stt,
            );
            match res {
                Err(e) => assert!(
                    format!("{e:#}").contains("could not save the recording"),
                    "{e:#}"
                ),
                Ok(_) => panic!("a failed recording write must not answer ok"),
            }
            return;
        }
        let home = scratch_dir("upload");
        // A file where the recordings folder belongs: the WAV write fails.
        let data = home.join(".local/share/bolo");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("recordings"), "").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "web::tests::an_upload_whose_recording_cannot_be_saved_is_an_error",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!data.join("history.jsonl").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn test_image_route_refuses_files_outside_the_sessions_dir() {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let cfg = Config::load(std::path::Path::new("config.toml")).unwrap();
        for path in [
            "/etc/passwd",
            "/tmp/../etc/passwd",
            "/etc/%2e%2e/etc/passwd",
        ] {
            let res = route(
                "GET",
                &format!("/api/image?path={path}"),
                "",
                &[],
                Path::new("config.toml"),
                &shared,
                &cfg,
                &start_tx,
                &pipeline_tx,
                &stt,
            )
            .unwrap();
            assert!(matches!(res, WebResponse::NotFound), "{path} was served");
        }
    }

    #[test]
    fn test_session_image_serves_only_regular_files_inside_the_sessions_dir() {
        let root = scratch_dir("images");
        let sessions = root.join("data/sessions");
        let session = sessions.join("session_1");
        std::fs::create_dir_all(&session).unwrap();
        let shot = session.join("context-1.png");
        std::fs::write(&shot, b"mock-png-data").unwrap();
        let secret = root.join("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, session.join("context-2.png")).unwrap();
        let (s, r) = (sessions.display(), root.display());

        // The dashboard's own request: the full path, percent-encoded.
        let encoded = shot.to_string_lossy().replace('/', "%2F");
        assert_eq!(
            session_image(&sessions, &encoded),
            Some(shot.canonicalize().unwrap())
        );

        for refused in [
            format!("{s}/../../secret.txt"),
            format!("{s}/%2e%2e/%2e%2e/secret.txt"),
            format!("{s}/%2E%2E/%2E%2E/secret.txt"),
            format!("/tmp/..{r}/secret.txt"),
            format!("{s}/session_1/context-2.png"),
            format!("{s}/session_1"),
            format!("{s}/session_1/missing.png"),
            secret.to_string_lossy().to_string(),
        ] {
            assert_eq!(
                session_image(&sessions, &refused),
                None,
                "{refused} was served"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn test_only_the_dashboards_own_origin_is_answered() {
        let ok = |m, h, o| request_allowed(m, h, o, 4525);
        // The dashboard page itself, and local tools that send no Origin.
        assert!(ok("GET", Some("127.0.0.1:4525"), None));
        assert!(ok("GET", Some("localhost:4525"), None));
        assert!(ok(
            "GET",
            Some("LocalHost:4525"),
            Some("http://localhost:4525")
        ));
        assert!(ok(
            "POST",
            Some("127.0.0.1:4525"),
            Some("http://127.0.0.1:4525")
        ));
        assert!(ok(
            "DELETE",
            Some("127.0.0.1:4525"),
            Some("http://localhost:4525")
        ));

        // DNS rebinding: the page's own host name arrives as the Host.
        assert!(!ok("GET", Some("evil.example:4525"), None));
        assert!(!ok("GET", Some("evil.example"), None));
        assert!(!ok("GET", Some("127.0.0.1:4526"), None));
        assert!(!ok("GET", Some("127.0.0.1"), None));
        assert!(!ok("GET", None, None));

        // Another site's page, on any method.
        for method in ["GET", "HEAD", "POST", "PUT", "DELETE"] {
            for origin in [
                "https://evil.example",
                "null",
                "http://127.0.0.1:3000",
                "https://127.0.0.1:4525",
                "http://127.0.0.1:4525.evil.example",
            ] {
                assert!(
                    !ok(method, Some("127.0.0.1:4525"), Some(origin)),
                    "{method} from {origin} was answered"
                );
            }
        }
        // A state change must say where it comes from.
        for method in ["POST", "PUT", "DELETE"] {
            assert!(!ok(method, Some("127.0.0.1:4525"), None));
        }
    }

    /// Runs `handle` behind a real socket, like `serve` does.
    fn spawn_dashboard(config_path: PathBuf) -> u16 {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || {
            let (start_tx, _start_rx) = unbounded();
            let (pipeline_tx, _pipeline_rx) = unbounded();
            let stt: Arc<dyn SttProvider> = Arc::new(DummyStt);
            let shared = Arc::new(Mutex::new(Shared::default()));
            let cfg = Config::load(&config_path).unwrap();
            for request in server.incoming_requests() {
                handle(
                    request,
                    port,
                    &config_path,
                    &shared,
                    &cfg,
                    &start_tx,
                    &pipeline_tx,
                    &stt,
                );
            }
        });
        port
    }

    /// Sends one raw HTTP request and returns the status line and headers.
    fn raw_request(port: u16, request: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply.split("\r\n\r\n").next().unwrap().to_string()
    }

    #[test]
    fn test_dashboard_refuses_foreign_hosts_and_origins_and_never_allows_cors() {
        let config_path = scratch_config("http");
        let before = std::fs::read_to_string(&config_path).unwrap();
        let port = spawn_dashboard(config_path.clone());
        let get = |extra: &str| {
            raw_request(
                port,
                &format!(
                    "GET /api/image?path=/etc/passwd HTTP/1.1\r\n{extra}Connection: close\r\n\r\n"
                ),
            )
        };
        let post = |extra: &str| {
            raw_request(
                port,
                &format!(
                    "POST /api/config HTTP/1.1\r\n{extra}Content-Type: application/json\r\n\
                     Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                ),
            )
        };
        let host = format!("Host: 127.0.0.1:{port}\r\n");
        let own = format!("{host}Origin: http://127.0.0.1:{port}\r\n");

        assert!(get(&host).starts_with("HTTP/1.1 404"), "{}", get(&host));
        let rebound = format!("Host: evil.example:{port}\r\n");
        assert!(
            get(&rebound).starts_with("HTTP/1.1 403"),
            "{}",
            get(&rebound)
        );
        let foreign = format!("{host}Origin: https://evil.example\r\n");
        assert!(
            get(&foreign).starts_with("HTTP/1.1 403"),
            "{}",
            get(&foreign)
        );
        assert!(
            post(&foreign).starts_with("HTTP/1.1 403"),
            "{}",
            post(&foreign)
        );
        assert!(post(&host).starts_with("HTTP/1.1 403"), "{}", post(&host));
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);

        let reply = post(&own);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        let reply = reply.to_ascii_lowercase();
        assert!(!reply.contains("access-control-allow-origin"), "{reply}");
        assert!(
            reply.contains("cross-origin-resource-policy: same-origin"),
            "{reply}"
        );
        let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    }

    #[test]
    fn test_state_includes_enhance_and_smart_code() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let s = state(Path::new("config.toml"), &shared, &DummyStt).unwrap();
        assert!(s.get("enhance_model").is_some());
        assert!(s.get("has_groq_api_key").is_some());
        assert!(s.get("smart_code").is_some());
        assert!(s.get("jev_enabled").is_some());
        assert!(s.get("jev_model").is_some());
        assert!(s.get("jev_timeout_ms").is_some());
        assert!(s.get("has_openrouter_api_key").is_some());
    }

    #[test]
    fn the_poll_carries_what_the_page_reads_from_it() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let answer = poll(Path::new("config.toml"), &shared, &DummyStt, "").unwrap();
        let (_, script) = APP_HTML.split_once("await api(`poll?").unwrap();
        let (script, _) = script.split_once("catch").unwrap();
        for name in script.split("data.").skip(1) {
            let name: String = name
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            assert!(answer.get(&name).is_some(), "the poll has no {name}");
        }
    }

    #[test]
    fn a_save_that_did_not_see_the_last_change_answers_409_with_it() {
        let now = crate::saving::Shown {
            text: "a long note".to_string(),
            version: "1".to_string(),
        };
        let answer = build_response(Ok(WebResponse::Changed(now)), "PUT", "/api/scratchpad");
        assert_eq!(answer.status_code().0, 409);
    }

    #[test]
    fn test_state_includes_the_pill_settings() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let s = state(Path::new("config.toml"), &shared, &DummyStt).unwrap();
        assert_eq!(s["pill_style"], "small");
        assert_eq!(s["pill_show_when_idle"], true);
        assert_eq!(s["pill_live_words"], true);
        assert_eq!(s["pill_supported"], cfg!(target_os = "macos"));
    }

    /// A private copy of the shipped config, so a test never edits the repo's.
    fn scratch_config(tag: &str) -> PathBuf {
        let path = scratch_dir(tag).join("config.toml");
        std::fs::copy("config.toml", &path).unwrap();
        path
    }

    fn post_config(
        body: &str,
        config_path: &Path,
        shared: &Arc<Mutex<Shared>>,
    ) -> anyhow::Result<Value> {
        post_config_with(Arc::new(DummyStt), body, config_path, shared)
    }

    fn post_config_with(
        stt: Arc<dyn SttProvider>,
        body: &str,
        config_path: &Path,
        shared: &Arc<Mutex<Shared>>,
    ) -> anyhow::Result<Value> {
        let (start_tx, _start_rx) = unbounded();
        let (pipeline_tx, _pipeline_rx) = unbounded();
        let cfg = Config::load(config_path).unwrap();
        match route(
            "POST",
            "/api/config",
            body,
            body.as_bytes(),
            config_path,
            shared,
            &cfg,
            &start_tx,
            &pipeline_tx,
            &stt,
        )? {
            WebResponse::Json(v) => Ok(v),
            _ => panic!("expected JSON"),
        }
    }

    #[test]
    fn test_pill_settings_round_trip_through_api_config_and_apply_live() {
        use crate::events::testing::{next, subscribe};
        let path = scratch_config("pill");
        let hub = crate::events::EventHub::spawn(PillConfig::default());
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().events = hub.clone();
        let events = subscribe(&hub);

        let reply = post_config(
            r#"{"pill_style":"large","pill_show_when_idle":false,"pill_live_words":false}"#,
            &path,
            &shared,
        )
        .unwrap();

        // The pill is applied live: no restart, and subscribers hear about it.
        assert_eq!(reply["needs_restart"], false);
        assert_eq!(
            next(&events),
            json!({ "type": "config", "style": "large", "show_idle": false, "live_words": false })
        );
        assert_eq!(hub.pill().style, PillStyle::Large);
        let saved = Config::load(&path).unwrap().pill;
        assert_eq!(saved.style, PillStyle::Large);
        assert!(!saved.show_when_idle);
        assert!(!saved.live_words);
        let s = state(&path, &shared, &DummyStt).unwrap();
        assert_eq!(s["pill_style"], "large");
        assert_eq!(s["pill_show_when_idle"], false);

        // Other settings still ask for a restart, and leave the pill alone.
        let reply = post_config(r#"{"notifications":false}"#, &path, &shared).unwrap();
        assert_eq!(reply["needs_restart"], true);
        assert_eq!(Config::load(&path).unwrap().pill.style, PillStyle::Large);

        // One request can carry both kinds; the pill part still lands.
        let reply = post_config(
            r#"{"notifications":true,"pill_style":"hidden"}"#,
            &path,
            &shared,
        )
        .unwrap();
        assert_eq!(reply["needs_restart"], true);
        assert_eq!(Config::load(&path).unwrap().pill.style, PillStyle::Hidden);
        assert!(Config::load(&path).unwrap().daemon.notifications);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_sounds_setting_saves_and_applies_live() {
        let path = scratch_config("sounds");
        let shared = Arc::new(Mutex::new(Shared::default()));

        // Sounds on/off applies at once: no restart.
        let reply = post_config(r#"{"sounds":false}"#, &path, &shared).unwrap();
        assert_eq!(reply["needs_restart"], false);
        assert!(!Config::load(&path).unwrap().daemon.sounds);
        assert_eq!(state(&path, &shared, &DummyStt).unwrap()["sounds"], false);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn going_back_from_parakeet_to_whisper_needs_no_restart() {
        use crate::stt::parakeet::{Parakeet, ParakeetStt};
        let path = scratch_config("back");
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stt = Arc::new(ParakeetStt {
            parakeet: Parakeet::start(),
            whisper: Arc::new(DummyStt),
        });
        let save = |body: &str| {
            let saved = post_config_with(stt.clone(), body, &path, &shared).unwrap();
            saved["needs_restart"].as_bool().unwrap()
        };
        assert!(save(r#"{"provider":"groq"}"#));
        assert!(!save(r#"{"provider":"whisper"}"#));
        assert!(stt.parakeet.note().starts_with("Whisper does the work"));
        // From Whisper alone there is nothing to go back from.
        let saved = post_config(r#"{"provider":"whisper"}"#, &path, &shared).unwrap();
        assert_eq!(saved["needs_restart"], true);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_unknown_pill_style_is_rejected_and_nothing_is_saved() {
        let path = scratch_config("badpill");
        let before = std::fs::read_to_string(&path).unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));

        let err =
            post_config(r#"{"sounds":false,"pill_style":"huge"}"#, &path, &shared).unwrap_err();

        assert!(err.to_string().contains("unknown pill style"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_setting_that_would_stop_the_next_start_is_refused() {
        let path = scratch_config("refused");
        let before = std::fs::read_to_string(&path).unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        for change in [
            r#"{"provider":""}"#,
            r#"{"provider":"fasterwhisper"}"#,
            r#"{"model":""}"#,
            r#"{"method":"telepathy"}"#,
            r#"{"jev_timeout_ms":-1}"#,
        ] {
            // One good setting beside the bad one: neither is saved.
            let change = change.replace('}', r#","notifications":false}"#);
            let saved = post_config(&change, &path, &shared);
            Config::load(&path).unwrap_or_else(|e| panic!("no start after {change}: {e}"));
            assert!(saved.is_err(), "saved {change}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn bolo_starts_with_every_engine_the_page_offers() {
        let path = scratch_config("engines");
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (_, list) = APP_HTML.split_once(r#"id="settingProvider""#).unwrap();
        let (list, _) = list.split_once("</select>").unwrap();
        let engines: Vec<&str> = list
            .split(r#"value=""#)
            .skip(1)
            .map(|option| option.split('"').next().unwrap())
            .collect();
        assert_eq!(engines.len(), 4, "{engines:?}");
        for engine in engines {
            let saved = post_config(&json!({ "provider": engine }).to_string(), &path, &shared);
            if engine == "parakeet" && !PARAKEET_SUPPORTED {
                assert!(saved.unwrap_err().to_string().contains("only for Macs"));
                continue;
            }
            saved.unwrap();
            Config::load(&path).unwrap_or_else(|e| panic!("no start with {engine:?}: {e}"));
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Like `raw_request`, with the body (de-chunked: tiny_http chunks big bodies, and a
    /// chunk boundary can fall inside a multi-byte character).
    fn raw_full(port: u16, request: &str) -> (String, String) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        let split = reply
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(reply.len());
        let head = String::from_utf8_lossy(&reply[..split]).to_string();
        let raw = reply.get(split + 4..).unwrap_or(&[]);
        let body = if head.to_lowercase().contains("transfer-encoding: chunked") {
            let mut out = Vec::new();
            let mut rest = raw;
            while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
                let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).trim(), 16)
                    .unwrap_or(0);
                if size == 0 {
                    break;
                }
                out.extend_from_slice(&rest[eol + 2..eol + 2 + size]);
                rest = &rest[eol + 2 + size + 2..];
            }
            out
        } else {
            raw.to_vec()
        };
        (head, String::from_utf8_lossy(&body).to_string())
    }

    /// A dashboard whose `[library]` section is `library_toml`.
    fn library_dashboard(tag: &str, library_toml: &str) -> u16 {
        let config_path = scratch_config(tag);
        let mut text = std::fs::read_to_string(&config_path).unwrap();
        text.push_str("\n[library]\n");
        text.push_str(library_toml);
        std::fs::write(&config_path, text).unwrap();
        spawn_dashboard(config_path)
    }

    fn lib_get(port: u16, path: &str) -> (String, String) {
        raw_full(
            port,
            &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
    }

    fn lib_post(port: u16, path: &str, origin: Option<&str>, body: &str) -> (String, String) {
        let origin = origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        raw_full(
            port,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{origin}Content-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    #[test]
    fn test_library_tab_says_disabled_until_turned_on_and_serves_its_page() {
        let port = library_dashboard("lib-off", "enabled = false\n");
        let (head, body) = lib_get(port, "/api/library/status");
        assert!(head.starts_with("HTTP/1.1 503"), "{head}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["state"],
            "disabled"
        );
        // the page and script are static and always served: the page explains how to turn it on
        let (head, body) = lib_get(port, "/library");
        assert!(
            head.starts_with("HTTP/1.1 200") && head.contains("text/html"),
            "{head}"
        );
        assert!(!body.is_empty());
        let (head, body) = lib_get(port, "/library.js");
        assert!(
            head.starts_with("HTTP/1.1 200") && head.contains("text/javascript"),
            "{head}"
        );
        assert!(!body.is_empty());
        // starting it while disabled does nothing
        let own = format!("http://127.0.0.1:{port}");
        let (head, _) = lib_post(port, "/api/library/start", Some(&own), "{}");
        assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    }

    #[test]
    fn test_library_not_running_answers_starting_and_never_blocks_the_dashboard() {
        let root = std::env::temp_dir().join(format!("bl-web-none-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let port = library_dashboard(
            "lib-down",
            &format!("enabled = true\ndir = \"{}\"\n", root.join("lib").display()),
        );
        let started = std::time::Instant::now();
        let (head, body) = lib_get(port, "/api/library/status");
        assert!(head.starts_with("HTTP/1.1 503"), "{head}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["state"],
            "starting"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // the rest of the dashboard is unaffected
        let (head, _) = lib_get(port, "/api/state");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn test_library_requests_are_forwarded_and_guarded_like_the_rest_of_the_dashboard() {
        let (lib_cfg, root) = crate::library::testkit::serve_synthetic("web", 90);
        let port = library_dashboard(
            "lib-on",
            &format!(
                "enabled = true\ndir = \"{}\"\nhistory = \"{}\"\nregistry = \"{}\"\nrouters = [\"firstmate\"]\n",
                lib_cfg.dir, lib_cfg.history, lib_cfg.registry
            ),
        );
        let own = format!("http://127.0.0.1:{port}");
        // a GET reaches the library process and comes back with its own status and body
        let (head, body) = lib_get(port, "/api/library/status");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}\n{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["prompts"], 90);
        assert_eq!(v["state"], "ready");
        assert!(
            !head.to_lowercase().contains("access-control-allow"),
            "no CORS: {head}"
        );
        assert!(head.contains("same-origin"), "{head}");
        let (head, body) = lib_get(port, "/api/library/overview");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(serde_json::from_str::<Value>(&body).unwrap()["projects"].is_array());
        // a library error status is passed through, not turned into a 200 or a 500
        let (head, _) = lib_get(port, "/api/library/prompt/not-hex");
        assert!(head.starts_with("HTTP/1.1 400"), "{head}");
        let (head, _) = lib_get(port, "/api/library/nothing-here");
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");

        // an owner action from the dashboard's own origin works...
        let (head, body) = lib_post(
            port,
            "/api/library/action",
            Some(&own),
            r#"{"type":"create_project","name":"Dash Test","description":""}"#,
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}\n{body}");
        // ...and from anywhere else it is refused before it reaches the library
        for (origin, host) in [
            (Some("http://evil.example"), format!("127.0.0.1:{port}")),
            (None, format!("127.0.0.1:{port}")),
            (Some(own.as_str()), format!("evil.example:{port}")),
        ] {
            let origin_line = origin
                .map(|o| format!("Origin: {o}\r\n"))
                .unwrap_or_default();
            let body = r#"{"type":"create_project","name":"Evil","description":""}"#;
            let (head, _) = raw_full(
                port,
                &format!(
                    "POST /api/library/action HTTP/1.1\r\nHost: {host}\r\n{origin_line}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert!(
                head.starts_with("HTTP/1.1 403"),
                "{origin:?} {host}: {head}"
            );
        }
        let (head, _) = raw_full(port, &format!("GET /api/library/status HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 403"), "DNS rebinding: {head}");
        let (head, _) = raw_full(port, &format!("GET /api/library/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\nConnection: close\r\n\r\n"));
        assert!(
            head.starts_with("HTTP/1.1 403"),
            "foreign page reading: {head}"
        );
        // the evil project was never created
        let (_, body) = lib_get(port, "/api/library/overview");
        assert!(!body.contains("Evil") && body.contains("Dash Test"));

        // only GET and POST, and only the library's own paths
        let (head, _) = raw_full(port, &format!("DELETE /api/library/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {own}\r\nConnection: close\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 405"), "{head}");
        for bad in [
            "/api/library/../state",
            "/api/library/a//b",
            "/api/library/",
            "/api/library/status%00",
            "/api/library/a b",
        ] {
            let (head, _) = lib_get(port, bad);
            assert!(
                head.starts_with("HTTP/1.1 400") || head.starts_with("HTTP/1.1 404"),
                "{bad}: {head}"
            );
        }
        // a body over the limit is refused
        let big = "x".repeat(1_100_000);
        let (head, _) = lib_post(port, "/api/library/action", Some(&own), &big);
        assert!(
            head.starts_with("HTTP/1.1 413"),
            "{}",
            &head[..head.len().min(40)]
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
