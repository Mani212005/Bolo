//! Several screen captures in one daemon run, against a fake Screenshot portal
//! on a private session bus. The daemon asks for a capture many times per run,
//! so every one must reach the portal.
//!
//! The captures run in a child copy of this test binary, so that the portal
//! connection the library keeps for the life of a process starts out fresh and
//! points at the private bus, and so that a capture that hangs can be killed.

use super::linux::capture_shot;
use super::shot::{self, Budget};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zbus::message::Header;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{fdo, interface, Connection};

const CAPTURES: usize = 3;
/// What one capture may take against a portal that answers at once.
const CAPTURE_LIMIT: Duration = Duration::from_secs(20);
const CHILD_TEST: &str = "vision::linux_portal_tests::captures_in_a_row";

/// Answers every screenshot request with a picture, like the real portal does
/// once the user has selected an area.
struct FakePortal {
    requests: Arc<AtomicUsize>,
    dir: PathBuf,
}

#[interface(name = "org.freedesktop.portal.Screenshot")]
impl FakePortal {
    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }

    async fn screenshot(
        &self,
        _parent_window: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<OwnedObjectPath> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        let token = options
            .get("handle_token")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("token");
        let interactive = options
            .get("interactive")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let sender = header
            .sender()
            .map(|s| s.trim_start_matches(':').replace('.', "_"))
            .unwrap_or_default();
        let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");

        let frame = shot::test_frame(1280, 720);
        let picture = if interactive {
            kernels::crop(&frame, 300, 200, 400, 250)
        } else {
            frame
        };
        let file = self.dir.join(format!("shot-{n}.png"));
        picture
            .save(&file)
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;

        // The answer comes as a signal on the request object, after the call returns.
        let connection = connection.clone();
        let signal_path = path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let uri = format!("file://{}", file.display());
            let results = HashMap::from([("uri", Value::from(uri))]);
            let _ = connection
                .emit_signal(
                    None::<&str>,
                    ObjectPath::try_from(signal_path).unwrap(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results),
                )
                .await;
        });
        OwnedObjectPath::try_from(path).map_err(|e| fdo::Error::Failed(e.to_string()))
    }
}

/// A `dbus-daemon` of its own, so nothing here touches the user's session.
struct PrivateBus {
    child: Child,
    address: String,
    dir: PathBuf,
}

impl PrivateBus {
    fn start() -> Option<PrivateBus> {
        let dir = std::env::temp_dir().join(format!("bolo-portal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address=unix:path={}", dir.join("bus").display()))
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let mut address = String::new();
        BufReader::new(child.stdout.take()?)
            .read_line(&mut address)
            .ok()?;
        Some(PrivateBus {
            child,
            address: address.trim().to_string(),
            dir,
        })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Serves the fake portal on `bus` from a thread of its own until the process ends.
fn serve_portal(bus: &PrivateBus, requests: Arc<AtomicUsize>, dir: &Path) {
    let address = bus.address.clone();
    let dir = dir.to_path_buf();
    let (up_tx, up_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let connection = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name("org.freedesktop.portal.Desktop")
                .unwrap()
                .serve_at(
                    "/org/freedesktop/portal/desktop",
                    FakePortal { requests, dir },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            up_tx.send(()).unwrap();
            let _keep = connection;
            std::future::pending::<()>().await;
        });
    });
    up_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the fake portal did not start");
}

/// The captures themselves, run by the test below in a child process whose
/// session bus is the private one.
#[test]
#[ignore = "run by every_capture_in_one_run_reaches_the_portal, in a child process"]
fn captures_in_a_row() {
    for n in 1..=CAPTURES {
        let started = Instant::now();
        let called_back = std::cell::Cell::new(false);
        let shot = capture_shot(Budget::STANDARD, &|| called_back.set(true))
            .unwrap_or_else(|e| panic!("capture {n} failed: {e:#}"));
        assert!(called_back.get(), "capture {n} never reported it landed");
        assert_eq!(shot.crop.dimensions().0, 406, "capture {n}: wrong picture");
        eprintln!("capture {n} took {} ms", started.elapsed().as_millis());
    }
}

#[test]
fn every_capture_in_one_run_reaches_the_portal() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("skipped: no dbus-daemon on this machine");
        return;
    };
    let dir = bus.dir.join("shots");
    std::fs::create_dir_all(&dir).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    serve_portal(&bus, Arc::clone(&requests), &dir);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--exact", "--ignored", "--nocapture"])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Each capture is two portal requests: the whole display, then the selected area.
    let deadline = Instant::now() + CAPTURE_LIMIT * CAPTURES as u32;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut log = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut log);
    }
    let reached = requests.load(Ordering::SeqCst);
    assert!(
        status.is_some_and(|s| s.success()) && reached == 2 * CAPTURES,
        "{CAPTURES} captures in one run sent {reached} portal requests (expected {}); child: {status:?}\n{log}",
        2 * CAPTURES
    );
}
