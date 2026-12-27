//! The Parakeet speech model: 483 MB, downloaded once, each file checked.

use anyhow::Context;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SOURCE: &str = "https://huggingface.co/FluidInference/parakeet-tdt-0.6b-v3-coreml/resolve/7dd20fe6b1797d35f5e3307e8b1732d9a178edfe";
/// SHA-256, size and path of every file.
const FILES: &str = include_str!("../../../assets/parakeet/files.txt");
/// The model, and the copy that macOS prepares for the Neural Engine.
const ROOM: u64 = 2_000_000_000;

/// The folder with the complete model, after downloading what is not there.
/// `suspicious` also checks what is there: the model did not work.
/// `progress` hears the percentage while a download runs, and ends it by failing.
pub fn ensure(
    suspicious: bool,
    progress: &dyn Fn(u64) -> anyhow::Result<()>,
) -> anyhow::Result<PathBuf> {
    let dir = crate::stt::whisper::models_dir().join("parakeet-tdt-0.6b-v3");
    ensure_in(&dir, SOURCE, FILES, ROOM, suspicious, progress)?;
    Ok(dir)
}

struct File<'a> {
    sha256: &'a str,
    size: u64,
    path: &'a str,
}

fn parse(files: &str) -> Vec<File<'_>> {
    files
        .lines()
        .map(|line| {
            let mut parts = line.splitn(3, ' ');
            let mut next = || parts.next().expect("three columns");
            File {
                sha256: next(),
                size: next().parse().expect("a size"),
                path: next(),
            }
        })
        .collect()
}

impl File<'_> {
    fn is_there(&self, dir: &Path, check: bool) -> bool {
        let path = dir.join(self.path);
        std::fs::metadata(&path).is_ok_and(|file| file.len() == self.size)
            && (!check || sha256(&path).is_ok_and(|sum| sum == self.sha256))
    }
}

fn ensure_in(
    dir: &Path,
    source: &str,
    files: &str,
    room: u64,
    suspicious: bool,
    progress: &dyn Fn(u64) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let files = parse(files);
    let total: u64 = files.iter().map(|file| file.size).sum();
    let missing: Vec<_> = files
        .iter()
        .filter(|file| !file.is_there(dir, suspicious))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let mut done = total - missing.iter().map(|file| file.size).sum::<u64>();
    let mut shown = done * 100 / total;
    progress(shown)?;
    anyhow::ensure!(
        free_space(dir)? >= room,
        "the disk has less than {} GB of free space",
        room / 1_000_000_000
    );
    eprintln!("[parakeet] downloading the model from {source}");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for file in missing {
        let path = dir.join(file.path);
        std::fs::create_dir_all(path.parent().expect("a file is in a folder"))?;
        // Another Bolo may be downloading too.
        let partial = path.with_extension(format!("{}.partial", std::process::id()));
        let fetched = runtime.block_on(async {
            let url = format!("{source}/{}", file.path);
            let mut answer = client.get(url).send().await?.error_for_status()?;
            let mut out = std::fs::File::create(&partial)?;
            while let Some(chunk) = answer.chunk().await? {
                out.write_all(&chunk)?;
                done += chunk.len() as u64;
                let percent = (done * 100 / total).min(100);
                if percent > shown {
                    shown = percent;
                    progress(shown)?;
                }
            }
            anyhow::ensure!(
                sha256(&partial)? == file.sha256,
                "the download is damaged: wrong checksum"
            );
            std::fs::rename(&partial, &path)?;
            anyhow::Ok(())
        });
        if fetched.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        fetched.with_context(|| format!("cannot download {}", file.path))?;
    }
    eprintln!("[parakeet] the model is complete");
    Ok(())
}

fn sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 1 << 20];
    loop {
        match file.read(&mut chunk)? {
            0 => break,
            n => hash.update(&chunk[..n]),
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn free_space(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: `dir` ends with a NUL, and `disk` is only read after statvfs filled it.
    let disk = unsafe {
        let mut disk = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(dir.as_ptr(), &mut disk) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        disk
    };
    // The types differ between macOS and Linux.
    #[allow(clippy::unnecessary_cast)]
    Ok(disk.f_bavail as u64 * disk.f_frsize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// A server with two files, and how often it was asked.
    fn server() -> (String, Arc<AtomicUsize>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                count.fetch_add(1, Ordering::SeqCst);
                let body = if request.url() == "/a.mlmodelc/hello" {
                    "hello"
                } else {
                    "abc"
                };
                let _ = request.respond(tiny_http::Response::from_string(body));
            }
        });
        (url, asked)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bolo-model-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_model_is_downloaded_once_and_repaired_when_it_does_not_work() {
        let (dir, (url, asked)) = (scratch("once"), server());
        let files = format!("{HELLO} 5 a.mlmodelc/hello\n{ABC} 3 abc.json\n");
        let shown = RefCell::new(Vec::new());
        let ensure = |check| {
            ensure_in(&dir, &url, &files, 0, check, &|p| {
                shown.borrow_mut().push(p);
                Ok(())
            })
        };
        ensure(false).unwrap();
        assert_eq!(
            std::fs::read(dir.join("a.mlmodelc/hello")).unwrap(),
            b"hello"
        );
        assert_eq!(*shown.borrow(), [0, 62, 100]);
        ensure(false).unwrap();
        ensure(true).unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        // The right size, but not the right file.
        std::fs::write(dir.join("abc.json"), "xyz").unwrap();
        ensure(true).unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert_eq!(std::fs::read(dir.join("abc.json")).unwrap(), b"abc");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_download_is_not_kept() {
        let (dir, (url, _)) = (scratch("damaged"), server());
        let files = format!("{HELLO} 3 abc.json\n");
        let error = ensure_in(&dir, &url, &files, 0, false, &|_| Ok(())).unwrap_err();
        assert!(format!("{error:#}").contains("checksum"), "{error:#}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_download_ends_when_nobody_wants_it_any_more() {
        let (dir, (url, asked)) = (scratch("unwanted"), server());
        let files = format!("{HELLO} 5 a.mlmodelc/hello\n{ABC} 3 abc.json\n");
        let error = ensure_in(&dir, &url, &files, 0, false, &|percent| {
            anyhow::ensure!(percent == 0, "not wanted");
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("not wanted"), "{error:#}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let left = std::fs::read_dir(dir.join("a.mlmodelc")).unwrap().count();
        assert_eq!(left, 0, "nothing half done stays");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_is_downloaded_to_a_full_disk() {
        let (dir, (url, asked)) = (scratch("full"), server());
        let files = format!("{ABC} 3 abc.json\n");
        let error = ensure_in(&dir, &url, &files, u64::MAX, false, &|_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("free space"), "{error:#}");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_list_names_the_whole_model() {
        let files = parse(FILES);
        assert_eq!(files.len(), 21);
        assert_eq!(files.iter().map(|f| f.size).sum::<u64>(), 483_105_645);
        assert!(files.iter().all(|f| f.sha256.len() == 64));
    }
}
