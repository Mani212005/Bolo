//! Helpers the tests of several modules share.

use std::path::PathBuf;

/// A new directory under the system temp dir, named from `tag`, the process id
/// and the clock. The prefix is short: a socket path under it has a length limit.
pub(crate) fn scratch_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bl-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A private copy of the shipped config, so a test never edits the repo's.
pub(crate) fn scratch_config(tag: &str) -> PathBuf {
    let path = scratch_dir(tag).join("config.toml");
    std::fs::copy("config.toml", &path).unwrap();
    path
}
