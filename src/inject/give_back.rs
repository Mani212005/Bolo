//! Gives the user's clipboard back after a Linux paste.
//!
//! The words have to stay on the clipboard until the app has read them, and
//! Linux cannot say when that is. Wayland and X11 tell the program that offers
//! the clipboard when someone reads it, but wl-copy does not pass that on, and
//! clipboard managers read every copy too, so a read does not mean the app
//! pasted. The words stay for [`GIVE_BACK_AFTER`], then the user's clipboard
//! comes back, unless the user or another dictation copied something since.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// How long the words stay on the clipboard after Ctrl+V: longer than an app
/// that is busy at Ctrl+V takes to read them.
pub const GIVE_BACK_AFTER: Duration = Duration::from_secs(10);

/// Text types, best first.
const TEXT: [&str; 5] = [
    super::clipboard::UTF8_TEXT,
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// X11 targets that are not data.
const NOT_DATA: [&str; 4] = ["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS"];

/// What the clipboard offers: its types, and its text if it has some.
#[derive(Debug, PartialEq, Eq)]
struct Offer {
    types: Vec<String>,
    text: Option<Vec<u8>>,
}

/// The part of the user's clipboard that comes back. wl-copy offers one type,
/// so this is the text if there is some, else a picture, else the first type.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    mime: String,
    data: Vec<u8>,
}

/// The user's clipboard while a dictation's words are on it.
pub struct Waiting {
    id: u64,
    users: Entry,
    words: Offer,
}

/// The user's clipboard a paste gives back.
pub enum Users {
    /// The earlier dictation's, whose words are still on the clipboard.
    Earlier(Waiting),
    /// What is on the clipboard now.
    Now(Entry),
}

/// At most one dictation waits: a later one takes over the user's clipboard.
static WAITING: Mutex<Option<Waiting>> = Mutex::new(None);
static LAST_ID: AtomicU64 = AtomicU64::new(0);

fn run(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("timeout")
        .arg("2")
        .arg(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn types() -> Vec<String> {
    let list = run("wl-paste", &["--list-types"])
        .or_else(|| run("xclip", &["-selection", "clipboard", "-o", "-t", "TARGETS"]))
        .unwrap_or_default();
    String::from_utf8_lossy(&list)
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !NOT_DATA.contains(t))
        .map(String::from)
        .collect()
}

/// The exact bytes of type `mime`, with no newline added.
fn read(mime: &str) -> Option<Vec<u8>> {
    run("wl-paste", &["--no-newline", "--type", mime])
        .or_else(|| run("xclip", &["-selection", "clipboard", "-o", "-t", mime]))
}

fn offer() -> Offer {
    let types = types();
    let text = TEXT
        .into_iter()
        .find(|t| types.iter().any(|have| have == t))
        .and_then(read);
    Offer { types, text }
}

/// The type of a clipboard without text that comes back.
fn picture_or_first(types: &[String]) -> Option<&String> {
    let png = types.iter().find(|t| *t == "image/png");
    png.or_else(|| types.iter().find(|t| t.starts_with("image/")))
        .or_else(|| types.first())
}

fn entry(offer: Offer) -> Option<Entry> {
    let (mime, data) = match offer.text {
        Some(text) => (TEXT[0].to_string(), text),
        None => {
            let mime = picture_or_first(&offer.types)?;
            (mime.clone(), read(mime)?)
        }
    };
    (!data.is_empty()).then_some(Entry { mime, data })
}

/// Before Bolo copies its words: the user's clipboard, to give back later.
/// Right after another dictation, the clipboard holds that one's words, and
/// the user's clipboard is the one it was keeping. That one stops waiting, so
/// its give-back cannot land in the middle of this paste.
pub fn before_words() -> Option<Users> {
    let mut waiting = WAITING.lock().unwrap();
    let now = offer();
    match waiting.take() {
        Some(it) if it.words == now => Some(Users::Earlier(it)),
        _ => entry(now).map(Users::Now),
    }
}

/// Once Ctrl+V has gone out with Bolo's words on the clipboard: keeps `users`
/// to give back. If the clipboard cannot be read, nothing comes back later
/// and the words stay, since a copy made meanwhile could not be told apart.
pub fn after_words(users: Users) -> Option<u64> {
    let users = match users {
        Users::Earlier(it) => it.users,
        Users::Now(entry) => entry,
    };
    let words = offer();
    words.text.as_ref()?;
    let id = LAST_ID.fetch_add(1, Ordering::Relaxed) + 1;
    *WAITING.lock().unwrap() = Some(Waiting { id, users, words });
    Some(id)
}

/// The words could not be copied: the earlier dictation waits again, and
/// this says which one to give back.
pub fn words_not_copied(users: Users) -> Option<u64> {
    let Users::Earlier(it) = users else {
        return None;
    };
    let id = it.id;
    *WAITING.lock().unwrap() = Some(it);
    Some(id)
}

/// Gives the user's clipboard back `after` from now, unless a later dictation
/// took over from dictation `id`.
pub fn give_back_in(after: Duration, id: u64) {
    let timer = std::thread::spawn(move || {
        sleep(after);
        give_back(id);
    });
    #[cfg(test)]
    manual::started(timer);
    // Outside tests the timer runs on its own.
    #[cfg(not(test))]
    drop(timer);
}

fn sleep(after: Duration) {
    #[cfg(test)]
    if manual::ON.load(Ordering::Relaxed) {
        return manual::sleep(after);
    }
    std::thread::sleep(after);
}

/// The clock of a test that says itself when the time of the give-backs has
/// come, instead of waiting for it: a busy machine cannot change the order.
#[cfg(test)]
pub(crate) mod manual {
    use super::{Duration, Mutex, Ordering};
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;
    use std::thread::{JoinHandle, ThreadId};

    /// Set by a test process: a give-back timer then sleeps until `fire`.
    pub(crate) static ON: AtomicBool = AtomicBool::new(false);
    /// The timers set and not fired yet.
    static TIMERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
    /// The timers fired, with the time that has come for them.
    static FIRED: Mutex<Vec<(ThreadId, Duration)>> = Mutex::new(Vec::new());
    static RANG: Condvar = Condvar::new();

    pub(super) fn started(timer: JoinHandle<()>) {
        if ON.load(Ordering::Relaxed) {
            TIMERS.lock().unwrap().push(timer);
        }
    }

    /// Sleeps until `fire`, and checks that the timer was set for the time
    /// that has come.
    pub(super) fn sleep(after: Duration) {
        let me = std::thread::current().id();
        let mut fired = FIRED.lock().unwrap();
        loop {
            if let Some(i) = fired.iter().position(|(id, _)| *id == me) {
                let (_, now) = fired.swap_remove(i);
                assert_eq!(after, now, "the give-back was set for the wrong time");
                return;
            }
            fired = RANG.wait(fired).unwrap();
        }
    }

    /// `after` has passed: wakes every timer set so far, and waits until
    /// their give-backs are done.
    pub(crate) fn fire(after: Duration) {
        let timers = std::mem::take(&mut *TIMERS.lock().unwrap());
        FIRED
            .lock()
            .unwrap()
            .extend(timers.iter().map(|t| (t.thread().id(), after)));
        RANG.notify_all();
        for timer in timers {
            timer.join().expect("a give-back timer failed");
        }
    }
}

fn give_back(id: u64) {
    let mut waiting = WAITING.lock().unwrap();
    if let Some(it) = waiting.take_if(|it| it.id == id) {
        restore(it);
    }
}

/// On quit or restart: gives the user's clipboard back now.
///
/// Known limit: under the default systemd user unit, the wl-copy or xclip
/// process that serves the restored clipboard is in the unit's cgroup and is
/// killed when the daemon exits. On a desktop without a clipboard manager the
/// clipboard can then be empty after a quit within the wait. With a clipboard
/// manager, or without the unit, it works. The words are never lost from the
/// app.
pub fn give_back_now() {
    if let Some(it) = WAITING.lock().unwrap().take() {
        restore(it);
    }
}

/// Runs with `WAITING` locked, so a dictation starting now waits for it.
fn restore(it: Waiting) {
    let now = offer();
    if now.text.is_none() || now != it.words {
        return; // unreadable, or the user copied something since
    }
    if let Err(e) = super::clipboard::copy(Some(&it.users.mime), &it.users.data) {
        eprintln!("[inject] could not give the clipboard back: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clipboard_without_text_gives_back_a_picture_first() {
        let types = |list: &[&str]| list.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let pick = |list: &[&str]| picture_or_first(&types(list)).cloned();
        assert_eq!(
            pick(&["text/html", "image/jpeg", "image/png"]).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            pick(&["text/html", "image/jpeg"]).as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(pick(&["text/uri-list"]).as_deref(), Some("text/uri-list"));
        assert_eq!(pick(&[]), None);
    }
}
