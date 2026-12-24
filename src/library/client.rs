//! The daemon's side of the library: a byte-forwarding client for the library's
//! Unix socket, and the helper that starts the library process on first use.
//!
//! The daemon never opens the library's store or runs a model. It forwards a
//! request with a short timeout; if the library is off, slow or crashed the
//! caller gets an error and dictation is unaffected.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Longest the dashboard waits for the library to answer.
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest request body the library accepts.
pub const MAX_BODY: usize = 1 << 20;

/// Sends one request over `sock` and returns `(status, body)`.
pub fn request(
    sock: &Path,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    timeout: Duration,
) -> std::io::Result<(u16, Vec<u8>)> {
    if body.len() > MAX_BODY {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "request body too large",
        ));
    }
    if path_and_query
        .bytes()
        .any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bad request path",
        ));
    }
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let head = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: library\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut reply = Vec::new();
    stream.take(MAX_BODY as u64 * 8).read_to_end(&mut reply)?;
    let split = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "no header end in the library's reply",
            )
        })?;
    let head = String::from_utf8_lossy(&reply[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad status line"))?;
    Ok((status, reply[split + 4..].to_vec()))
}

static LAST_SPAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Starts `bolo library serve` (detached) unless one was started in the last 20
/// seconds. Returns whether it spawned one.
pub fn start_process(config_path: &Path) -> bool {
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::Ordering;
    // Tests run this same binary; spawning it with `library serve` would run the suite.
    if cfg!(test) {
        return false;
    }
    let now = super::now_secs();
    let last = LAST_SPAWN.load(Ordering::SeqCst);
    if now.saturating_sub(last) < 20
        || LAST_SPAWN
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["library", "serve", "--config"])
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    match cmd.spawn() {
        Ok(child) => {
            eprintln!("[library] started the library process (pid {})", child.id());
            true
        }
        Err(e) => {
            eprintln!("[library] could not start the library process: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn sock(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "bolo-lib-cl-{tag}-{}-{}.sock",
            std::process::id(),
            nanos % 100000
        ))
    }

    #[test]
    fn a_request_round_trips_method_path_body_and_status() {
        let path = sock("rt");
        let listener = UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // The head and body arrive in separate writes; read until both are in.
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while !got.ends_with(b"\r\n\r\n{\"a\":1}") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "client closed before sending the whole request");
                got.extend_from_slice(&buf[..n]);
            }
            let got = String::from_utf8_lossy(&got).to_string();
            s.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            got
        });
        let (status, body) = request(
            &path,
            "POST",
            "/action?x=1",
            b"{\"a\":1}",
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!((status, body.as_slice()), (201, &b"ok"[..]));
        let got = t.join().unwrap();
        assert!(got.starts_with("POST /action?x=1 HTTP/1.1\r\n"), "{got}");
        assert!(got.contains("Content-Length: 7\r\n"));
        assert!(got.ends_with("{\"a\":1}"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_socket_a_silent_server_and_junk_all_fail_quickly() {
        let missing = sock("missing");
        assert!(request(&missing, "GET", "/status", b"", FORWARD_TIMEOUT).is_err());
        // a server that accepts and never answers hits the timeout, it does not hang
        let path = sock("silent");
        let listener = UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(700));
            drop(s);
        });
        let started = std::time::Instant::now();
        let err = request(&path, "GET", "/status", b"", Duration::from_millis(200)).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(650),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "{err:?}"
        );
        t.join().unwrap();
        let _ = std::fs::remove_file(&path);
        // a reply that is not HTTP is an error
        let path = sock("junk");
        let listener = UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0u8; 256];
            let _ = s.read(&mut b);
            s.write_all(b"garbage").unwrap();
        });
        assert!(request(&path, "GET", "/status", b"", Duration::from_secs(1)).is_err());
        t.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn oversized_bodies_and_control_characters_in_the_path_are_refused_before_connecting() {
        let p = sock("none");
        let big = vec![0u8; MAX_BODY + 1];
        let e = request(&p, "POST", "/action", &big, FORWARD_TIMEOUT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let e = request(&p, "GET", "/status\r\nX: y", b"", FORWARD_TIMEOUT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let e = request(&p, "GET", "/a b", b"", FORWARD_TIMEOUT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
}
