//! `bolo library serve`: the library as its own process, answering HTTP-shaped
//! requests on a Unix socket in its 0700 directory (so there is no TCP port and no
//! token). It exits after `idle_minutes` without a request, so it costs nothing
//! when the Library tab is closed.

use super::api;
use super::client::MAX_BODY;
use super::Library;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_HEAD: usize = 32 * 1024;

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    }
}

fn respond(stream: &mut UnixStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn read_request(stream: &mut UnixStream) -> Result<(String, String, Vec<u8>), (u16, &'static str)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return Err((400, "request head too large"));
        }
        let n = stream.read(&mut chunk).map_err(|_| (400, "read failed"))?;
        if n == 0 {
            return Err((400, "connection closed mid-request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (Some(method), Some(url)) = (parts.next(), parts.next()) else {
        return Err((400, "bad request line"));
    };
    let mut len = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().map_err(|_| (400, "bad content-length"))?;
            }
        }
    }
    if len > MAX_BODY {
        return Err((413, "body too large"));
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut chunk).map_err(|_| (400, "read failed"))?;
        if n == 0 {
            return Err((400, "body shorter than content-length"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Ok((method.to_string(), url.to_string(), body))
}

fn handle_connection(mut stream: UnixStream, lib: &Arc<Library>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    match read_request(&mut stream) {
        Ok((method, url, body)) => {
            // a bug in a handler must never take the process down with a half-written store
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                api::handle(lib, &method, &url, &body)
            }));
            match result {
                Ok(r) => respond(&mut stream, r.status, r.body.to_string().as_bytes()),
                Err(_) => respond(&mut stream, 500, br#"{"error":"internal error"}"#),
            }
        }
        Err((status, why)) => respond(
            &mut stream,
            status,
            format!("{{\"error\":\"{why}\"}}").as_bytes(),
        ),
    }
}

/// Binds the socket (refusing if another library process answers on it).
pub fn bind(sock: &Path) -> anyhow::Result<UnixListener> {
    if sock.exists() {
        if UnixStream::connect(sock).is_ok() {
            anyhow::bail!("a library process is already running on {}", sock.display());
        }
        std::fs::remove_file(sock)?;
    }
    let listener = UnixListener::bind(sock)?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves until idle for `idle`. With `idle` of `None` it never exits (tests).
pub fn run(lib: Arc<Library>, listener: UnixListener, idle: Option<Duration>) {
    let last = Arc::new(AtomicU64::new(super::now_secs()));
    if let Some(idle) = idle {
        let (lib, last) = (Arc::clone(&lib), Arc::clone(&last));
        let sock = lib.paths.socket();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            let quiet = super::now_secs().saturating_sub(last.load(Ordering::SeqCst));
            let syncing = lib.sync_state.lock().map(|s| s.running).unwrap_or(false);
            if quiet >= idle.as_secs() && !syncing {
                eprintln!("[library] idle for {quiet}s; exiting");
                let _ = std::fs::remove_file(&sock);
                std::process::exit(0);
            }
        });
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        last.store(super::now_secs(), Ordering::SeqCst);
        let lib = Arc::clone(&lib);
        std::thread::spawn(move || handle_connection(stream, &lib));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::api::tests::synthetic_library;
    use crate::library::client::{request, FORWARD_TIMEOUT};

    fn serve_in_thread(lib: Arc<Library>, root: &Path) -> std::path::PathBuf {
        let sock = root.join("lib.sock");
        let listener = bind(&sock).unwrap();
        std::thread::spawn(move || run(lib, listener, None));
        sock
    }

    #[test]
    fn requests_reach_the_api_over_the_socket_and_the_socket_is_private() {
        let (lib, root) = synthetic_library("srv", 60);
        let sock = serve_in_thread(Arc::clone(&lib), &root);
        assert_eq!(
            std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (status, body) = request(&sock, "GET", "/status", b"", FORWARD_TIMEOUT).unwrap();
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["state"], "ready");
        let (status, _) = request(&sock, "GET", "/missing", b"", FORWARD_TIMEOUT).unwrap();
        assert_eq!(status, 404);
        let (status, body) = request(&sock, "POST", "/action", b"{bad", FORWARD_TIMEOUT).unwrap();
        assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));
        // a background sync started over the socket finishes and is reported
        let (status, _) = request(&sock, "POST", "/sync", b"{}", FORWARD_TIMEOUT).unwrap();
        assert_eq!(status, 200);
        // Polls until the sync reports done, however slow the machine; the deadline
        // only catches a sync that never finishes.
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let (status, body) = request(&sock, "GET", "/status", b"", FORWARD_TIMEOUT).unwrap();
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(v["sync"]["error"].is_null(), "sync failed: {v}");
            if v["sync"]["running"] == false && v["prompts"] == 60 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sync did not finish: {v}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_answers_while_a_sync_holds_the_store() {
        let (lib, root) = synthetic_library("busy", 10);
        let sock = serve_in_thread(Arc::clone(&lib), &root);
        // A sync holds the store for as long as it ingests and rebuilds (seconds on a
        // big history or a loaded machine); the dashboard polls status meanwhile.
        lib.sync_state.lock().unwrap().running = true;
        let held = lib.store.lock().unwrap();
        let (status, body) = request(&sock, "GET", "/status", b"", FORWARD_TIMEOUT).unwrap();
        drop(held);
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["sync"]["running"], true);
        assert_eq!(v["state"], "ready");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_second_process_refuses_to_take_a_live_socket_and_a_stale_one_is_replaced() {
        let (lib, root) = synthetic_library("bind", 10);
        let sock = serve_in_thread(lib, &root);
        let err = bind(&sock).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        // a leftover file nobody listens on is replaced
        let stale = root.join("stale.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert!(stale.exists());
        assert!(bind(&stale).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_and_oversized_requests_get_an_error_not_a_crash() {
        let (lib, root) = synthetic_library("bad", 10);
        let sock = serve_in_thread(lib, &root);
        let raw = |bytes: &[u8]| -> String {
            let mut s = UnixStream::connect(&sock).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.write_all(bytes).unwrap();
            let _ = s.shutdown(std::net::Shutdown::Write);
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };
        assert!(raw(b"\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(raw(b"GET\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(
            raw(b"POST /action HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n")
                .starts_with("HTTP/1.1 413")
        );
        assert!(
            raw(b"POST /action HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort")
                .starts_with("HTTP/1.1 400")
        );
        assert!(
            raw(b"GET /status HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"),
            "still serving afterwards"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
