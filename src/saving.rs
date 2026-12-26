//! Writes the files a person edits: never half a file, and never over a
//! change that the one who saves has not seen.

use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

static SAVING: Mutex<()> = Mutex::new(());

/// Held while a file is read, changed and written back, so that two requests
/// cannot both start from the old text.
pub fn lock() -> MutexGuard<'static, ()> {
    SAVING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Replaces `path` in one step: a full disk or a crash leaves the old text.
/// A link stays a link, and the file keeps its permissions. A new file is
/// private.
pub fn replace(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    fs::create_dir_all(dir)?;
    let mode = fs::metadata(&path).map_or(0o600, |old| old.permissions().mode() & 0o777);
    let temp = dir.join(format!(
        ".{}.{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes.as_ref())?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&temp, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// A text file that a page shows and saves.
pub struct Document {
    pub path: PathBuf,
    /// What the page sees of the file.
    pub shown: fn(&str) -> String,
    /// The file with what the page sees replaced.
    pub with_shown: fn(&str, &str) -> String,
}

/// What a page sees, and a name for it that changes when it does.
#[derive(Debug, PartialEq, Eq)]
pub struct Shown {
    pub text: String,
    pub version: String,
}

impl Shown {
    fn new(text: String) -> Self {
        let version = Sha256::digest(text.as_bytes())[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self { text, version }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    /// With the new version.
    Yes(String),
    /// Nothing was written: the file is no longer what the page has read.
    Changed(Shown),
}

impl Document {
    fn file(&self) -> io::Result<String> {
        match fs::read_to_string(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            read => read,
        }
    }

    /// What the page sees now; nothing if the file cannot be read.
    pub fn read(&self) -> Shown {
        Shown::new((self.shown)(&self.file().unwrap_or_default()))
    }

    /// Saves `text` if the file still is the version the page has `read`.
    /// Saving the same text again is fine: the first answer may have got lost.
    pub fn save(&self, read: &str, text: &str) -> io::Result<Saved> {
        let _saving = lock();
        let file = self.file()?;
        let now = Shown::new((self.shown)(&file));
        let next = (self.with_shown)(&file, text);
        let shown = Shown::new((self.shown)(&next));
        if shown == now {
            return Ok(Saved::Yes(now.version));
        }
        if read != now.version {
            return Ok(Saved::Changed(now));
        }
        replace(&self.path, &next)?;
        Ok(Saved::Yes(shown.version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(tag: &str) -> PathBuf {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bolo-saving-{tag}-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn notes(path: PathBuf) -> Document {
        Document {
            path,
            shown: str::to_string,
            with_shown: |_, text| text.to_string(),
        }
    }

    #[test]
    fn a_page_cannot_save_over_a_text_it_has_not_seen() {
        let dir = folder("versions");
        let notes = notes(dir.join("scratchpad.md"));
        let (one, two) = (notes.read(), notes.read());
        assert_eq!(one.text, "");

        let Saved::Yes(version) = notes.save(&one.version, "a long note").unwrap() else {
            panic!("the first save was refused");
        };
        // The other page still has the empty text.
        let refused = notes.save(&two.version, ".").unwrap();
        assert_eq!(refused, Saved::Changed(notes.read()));
        // So has a page from before pages named a version.
        assert_eq!(notes.save("", ".").unwrap(), refused);
        assert_eq!(notes.read().text, "a long note");

        // The answer to a save got lost and the page tries again.
        let again = notes.save(&one.version, "a long note").unwrap();
        assert_eq!(again, Saved::Yes(version.clone()));
        assert!(matches!(
            notes.save(&version, "a longer note").unwrap(),
            Saved::Yes(_)
        ));
        assert_eq!(notes.read().text, "a longer note");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_save_leaves_the_old_text_and_nothing_else() {
        let dir = folder("failed");
        let path = dir.join("config.toml");
        // A folder in the place of the file: the last step fails.
        fs::create_dir(&path).unwrap();
        assert!(replace(&path, "new").is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // A file that cannot be read is not taken for an empty one.
        assert!(notes(path).save("", "new").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replaced_file_keeps_its_link_and_its_permissions() {
        let dir = folder("links");
        let (file, link) = (dir.join("dotfiles.toml"), dir.join("config.toml"));
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        replace(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o640);

        let key = dir.join("new/key.txt");
        replace(&key, "secret").unwrap();
        assert_eq!(mode(&key), 0o600);
        fs::remove_dir_all(dir).unwrap();
    }
}
