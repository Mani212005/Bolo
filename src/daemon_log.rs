use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const LOG_LIMIT: u64 = 1024 * 1024;
const LOG_NAME: &str = "bolo-daemon.log";
const ARCHIVE_NAME: &str = "bolo-daemon.log.1";

pub fn path() -> PathBuf {
    crate::userdata::config_dir().join(LOG_NAME)
}

/// Capture the background daemon's existing stdout and stderr, including
/// output from subprocesses. A foreground daemon keeps its caller's streams.
pub fn redirect() -> io::Result<()> {
    let dir = crate::userdata::config_dir();
    let mut log = RollingLog::open(&dir, LOG_LIMIT)?;
    let (mut reader, writer) = io::pipe()?;
    std::thread::Builder::new()
        .name("daemon-log".into())
        .spawn(move || {
            let mut chunk = [0; 8192];
            loop {
                let n = match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                // Keep draining if the disk fails so logging cannot stop dictation.
                let _ = log.write(&chunk[..n]);
            }
        })?;
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: both standard descriptors can be replaced and writer is
        // open for this call. dup2 leaves an independent descriptor behind.
        if unsafe { libc::dup2(writer.as_raw_fd(), fd) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

struct RollingLog {
    current: PathBuf,
    archive: PathBuf,
    file: File,
    size: u64,
    limit: u64,
}

impl RollingLog {
    fn open(dir: &Path, limit: u64) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let current = dir.join(LOG_NAME);
        let archive = dir.join(ARCHIVE_NAME);
        let file = Self::open_log(&current)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let mut log = Self {
            size: file.metadata()?.len(),
            current,
            archive,
            file,
            limit,
        };
        if log.size >= limit {
            let oversized = log.size > limit;
            log.rotate()?;
            if oversized {
                // Retain the most recent diagnostics from an unbounded legacy log.
                let mut archive = File::open(&log.archive)?;
                archive.seek(SeekFrom::End(-(limit as i64)))?;
                let mut tail = Vec::new();
                archive.take(limit).read_to_end(&mut tail)?;
                fs::write(&log.archive, tail)?;
            }
        }
        Ok(log)
    }

    fn open_log(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
    }

    fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        if self.size + chunk.len() as u64 > self.limit {
            self.rotate()?;
        }
        let result = self.file.write_all(chunk);
        self.size = match &result {
            Ok(()) => self.size + chunk.len() as u64,
            Err(_) => self.file.metadata()?.len(),
        };
        result
    }

    fn rotate(&mut self) -> io::Result<()> {
        match fs::rename(&self.current, &self.archive) {
            Ok(()) => {}
            // A previous rotation may have renamed the file but failed to reopen it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.file = Self::open_log(&self.current)?;
        self.size = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_live_and_keeps_one_archive() {
        let dir = std::env::temp_dir().join(format!("bolo-daemon-log-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut log = RollingLog::open(&dir, 10).unwrap();
        log.write(b"first\n").unwrap();
        log.write(b"second\n").unwrap();
        assert_eq!(fs::read(dir.join(ARCHIVE_NAME)).unwrap(), b"first\n");
        log.write(b"third\n").unwrap();
        assert_eq!(fs::read(dir.join(ARCHIVE_NAME)).unwrap(), b"second\n");
        assert_eq!(fs::read(dir.join(LOG_NAME)).unwrap(), b"third\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bounds_the_archive_when_migrating_an_oversized_log() {
        let dir =
            std::env::temp_dir().join(format!("bolo-daemon-log-legacy-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(LOG_NAME), b"older\nnewer\n").unwrap();
        let mut log = RollingLog::open(&dir, 6).unwrap();
        log.write(b"fresh\n").unwrap();
        assert_eq!(fs::read(dir.join(ARCHIVE_NAME)).unwrap(), b"newer\n");
        assert_eq!(fs::read(dir.join(LOG_NAME)).unwrap(), b"fresh\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
