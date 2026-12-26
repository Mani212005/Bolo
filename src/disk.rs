//! Running out of disk space: how much is left for Bolo's data, and what to
//! tell the user before a take that may not be saved and after one that was
//! not. Saving never holds up the paste; these only say what happened.

use std::io;
use std::path::Path;
use std::sync::Mutex;

/// Below this much free space a take may not be saved whole. While a take is
/// saved its speech is on disk about three times (the checkpoint, the
/// recording, the local speech engine's copy): about 6 MB a minute, so this
/// covers the longest take.
pub const LOW_SPACE_BYTES: u64 = 200_000_000;

/// Below this much free space not even a short take's recording fits.
const FULL_BYTES: u64 = 100_000;
const FULL_LEAD: &str = "Your disk is full.";

/// Bytes free to Bolo on the disk that holds `path` (or the nearest folder on
/// the way to it that exists yet). `None` when the system cannot say.
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    let dir = path.ancestors().find(|dir| dir.exists())?;
    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs fills the zeroed struct it is given; the path is a
    // valid, NUL-terminated C string that outlives the call.
    let stat = unsafe {
        let mut stat = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        stat
    };
    #[allow(clippy::unnecessary_cast)] // the field types differ by platform
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Whether a failed write failed because the disk (or the user's quota) is full.
pub fn is_full(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC) | Some(libc::EDQUOT))
}

fn size(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{} MB", bytes / 1_000_000)
    } else {
        format!("{} KB", bytes / 1000)
    }
}

/// The warning for a take that starts with `free` bytes left, if that is
/// too little.
pub fn low_space(free: u64) -> Option<String> {
    if free < FULL_BYTES {
        Some(format!("{FULL_LEAD} Bolo cannot save what you dictate until you free up some space; the text is still pasted."))
    } else if free < LOW_SPACE_BYTES {
        Some(format!(
            "Your disk is almost full ({} free). Bolo may not be able to save what you dictate; the text is still pasted.",
            size(free)
        ))
    } else {
        None
    }
}

/// [`low_space`] for Bolo's data disk right now. Once there is room again,
/// the rows a full disk kept out of the history go in.
pub fn low_space_warning() -> Option<String> {
    let free = free_bytes(&crate::userdata::data_dir())?;
    if free >= FULL_BYTES {
        let _ = crate::userdata::flush_unsaved_history();
    }
    low_space(free)
}

/// What a dictation (`what`: "this dictation") could not save, in plain
/// words, or `None` when everything was saved. `delivered`: its text was
/// pasted.
pub fn unsaved_message(
    what: &str,
    recording: Option<&io::Error>,
    history: Option<&io::Error>,
    delivered: bool,
) -> Option<String> {
    unsaved_text(what, recording, history, delivered, false)
}

/// [`unsaved_message`]; `later`: told after the dictation (on the
/// dashboard), when the disk may have room again, so it says what was so
/// then, not what is so now.
fn unsaved_text(
    what: &str,
    recording: Option<&io::Error>,
    history: Option<&io::Error>,
    delivered: bool,
    later: bool,
) -> Option<String> {
    let lost = match (recording.is_some(), history.is_some()) {
        (false, false) => return None,
        (true, false) => format!("the recording of {what} was not saved"),
        (false, true) => format!("{what} is not in History yet"),
        (true, true) => format!("{what} was not saved: no recording, and not in History yet"),
    };
    let errors: Vec<&io::Error> = recording.into_iter().chain(history).collect();
    let full = errors.iter().any(|e| is_full(e));
    let mut message = match (full, later) {
        (true, false) => format!("Your disk is full, so {lost}."),
        (true, true) => format!("Your disk was full when you last dictated, so {lost}."),
        (false, _) => {
            let why: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
            let when = if later { " when you last dictated" } else { "" };
            format!(
                "Bolo could not save everything{when}: {lost} ({}).",
                why.join("; ")
            )
        }
    };
    if history.is_some() {
        message.push_str(if delivered {
            " The text was still pasted; Alt+I types it again."
        } else {
            " Alt+I types the text."
        });
        message.push_str(match (full, later) {
            (true, false) => " It goes to History as soon as you free up some space; until then Bolo keeps it only while it runs.",
            (true, true) => " It will be saved to History once there is space; until then Bolo keeps it only while it runs.",
            (false, _) => " It goes to History as soon as Bolo can save again; until then Bolo keeps it only while it runs.",
        });
    } else if later {
        message.push_str(" Your words are in History.");
    } else if full {
        message.push_str(" Free up some space to keep your recordings.");
    }
    Some(message)
}

/// What to tell the user when Bolo quits with `left` dictations still kept
/// out of the history by `error`: they are gone once it has quit.
pub fn unsaved_at_quit(left: usize, error: &io::Error) -> String {
    let (dictations, their) = if left == 1 {
        ("1 dictation".to_string(), "Its")
    } else {
        (format!("{left} dictations"), "Their")
    };
    let why = if is_full(error) {
        "because your disk is full".to_string()
    } else {
        format!("({error})")
    };
    format!("Bolo could not save {dictations} to History {why}. {their} text is not kept after Bolo quits.")
}

/// What the last dictation could not save, until a later one saves again.
struct Unsaved {
    /// The audio id of a recording that was not saved, and why.
    recording: Option<(String, io::Error)>,
    history: Option<io::Error>,
    delivered: bool,
}

static LAST_UNSAVED: Mutex<Option<Unsaved>> = Mutex::new(None);

/// Records what the last dictation could not save; all `None`: it saved
/// everything.
pub fn set_last_unsaved(
    recording: Option<(String, io::Error)>,
    history: Option<io::Error>,
    delivered: bool,
) {
    let unsaved = (recording.is_some() || history.is_some()).then_some(Unsaved {
        recording,
        history,
        delivered,
    });
    *LAST_UNSAVED.lock().unwrap_or_else(|e| e.into_inner()) = unsaved;
}

/// What the dashboard shows about saving: a nearly full disk, and what the
/// last dictation could not save while that is still so.
pub fn notices() -> Vec<String> {
    let mut notices: Vec<String> = low_space_warning().into_iter().collect();
    let mut last = LAST_UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(unsaved) = last.as_mut() {
        let rows_waiting = crate::userdata::unsaved_history_rows();
        match unsaved.message_now(crate::userdata::recording_exists, rows_waiting) {
            Some(message) => notices.push(message),
            None => *last = None,
        }
    }
    notices
}

impl Unsaved {
    /// What is still not saved: recovery saves a recording from its
    /// checkpoint once there is room (`recording_saved` tells), and waiting
    /// rows go in with a later write.
    fn message_now(
        &mut self,
        recording_saved: impl Fn(&str) -> bool,
        rows_waiting: usize,
    ) -> Option<String> {
        if self
            .recording
            .as_ref()
            .is_some_and(|(audio_id, _)| recording_saved(audio_id))
        {
            self.recording = None;
        }
        if rows_waiting == 0 {
            self.history = None;
        }
        unsaved_text(
            "that dictation",
            self.recording.as_ref().map(|(_, e)| e),
            self.history.as_ref(),
            self.delivered,
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> io::Error {
        io::Error::from_raw_os_error(libc::ENOSPC)
    }

    #[test]
    fn a_nearly_full_disk_is_named_before_a_take() {
        assert_eq!(low_space(LOW_SPACE_BYTES), None);
        assert_eq!(
            low_space(12_345_678).unwrap(),
            "Your disk is almost full (12 MB free). Bolo may not be able to save what you dictate; the text is still pasted."
        );
        assert_eq!(
            low_space(4096).unwrap(),
            "Your disk is full. Bolo cannot save what you dictate until you free up some space; the text is still pasted."
        );
        assert!(low_space(150_000).unwrap().contains("(150 KB free)"));
    }

    #[test]
    fn a_full_disk_is_named_in_plain_words_after_a_take() {
        let what = "this dictation";
        assert_eq!(unsaved_message(what, None, None, true), None);
        assert_eq!(
            unsaved_message(what, None, Some(&full()), true).unwrap(),
            "Your disk is full, so this dictation is not in History yet. The text was still pasted; Alt+I types it again. It goes to History as soon as you free up some space; until then Bolo keeps it only while it runs."
        );
        assert_eq!(
            unsaved_message(what, Some(&full()), Some(&full()), true).unwrap(),
            "Your disk is full, so this dictation was not saved: no recording, and not in History yet. The text was still pasted; Alt+I types it again. It goes to History as soon as you free up some space; until then Bolo keeps it only while it runs."
        );
        assert_eq!(
            unsaved_message(what, Some(&full()), None, true).unwrap(),
            "Your disk is full, so the recording of this dictation was not saved. Free up some space to keep your recordings."
        );
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let message = unsaved_message(what, None, Some(&denied), false).unwrap();
        assert!(
            message.starts_with("Bolo could not save everything: this dictation is not in History yet (Permission denied"),
            "{message}"
        );
        assert!(message.contains("Alt+I types the text."), "{message}");
        assert!(
            message.ends_with("It goes to History as soon as Bolo can save again; until then Bolo keeps it only while it runs."),
            "{message}"
        );
    }

    #[test]
    fn quitting_with_dictations_still_out_of_history_says_they_are_lost() {
        assert_eq!(
            unsaved_at_quit(1, &full()),
            "Bolo could not save 1 dictation to History because your disk is full. Its text is not kept after Bolo quits."
        );
        assert_eq!(
            unsaved_at_quit(2, &full()),
            "Bolo could not save 2 dictations to History because your disk is full. Their text is not kept after Bolo quits."
        );
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let message = unsaved_at_quit(2, &denied);
        assert!(
            message.starts_with("Bolo could not save 2 dictations to History (Permission denied"),
            "{message}"
        );
    }

    #[test]
    fn the_dashboard_notice_says_what_was_so_when_you_dictated() {
        let mut unsaved = Unsaved {
            recording: Some(("rec_1".to_string(), full())),
            history: Some(full()),
            delivered: true,
        };
        assert_eq!(
            unsaved.message_now(|_| false, 1).unwrap(),
            "Your disk was full when you last dictated, so that dictation was not saved: no recording, and not in History yet. The text was still pasted; Alt+I types it again. It will be saved to History once there is space; until then Bolo keeps it only while it runs."
        );
        // The row went in once there was space; the recording did not.
        assert_eq!(
            unsaved.message_now(|_| false, 0).unwrap(),
            "Your disk was full when you last dictated, so the recording of that dictation was not saved. Your words are in History."
        );
        // Recovery saved the recording from its checkpoint.
        assert_eq!(unsaved.message_now(|id| id == "rec_1", 0), None);

        let mut unsaved = Unsaved {
            recording: Some(("rec_2".to_string(), full())),
            history: Some(full()),
            delivered: true,
        };
        assert_eq!(
            unsaved.message_now(|id| id == "rec_2", 1).unwrap(),
            "Your disk was full when you last dictated, so that dictation is not in History yet. The text was still pasted; Alt+I types it again. It will be saved to History once there is space; until then Bolo keeps it only while it runs."
        );
        assert_eq!(unsaved.message_now(|_| true, 0), None);

        let denied = io::Error::from_raw_os_error(libc::EACCES);
        let mut unsaved = Unsaved {
            recording: Some(("rec_3".to_string(), denied)),
            history: None,
            delivered: true,
        };
        let message = unsaved.message_now(|_| false, 0).unwrap();
        assert!(
            message.starts_with("Bolo could not save everything when you last dictated: the recording of that dictation was not saved (Permission denied"),
            "{message}"
        );
        assert!(
            message.ends_with(" Your words are in History."),
            "{message}"
        );
    }

    #[test]
    fn free_space_is_read_for_a_folder_that_does_not_exist_yet() {
        let missing = std::env::temp_dir().join("bolo-no-such-dir/below/it");
        assert!(free_bytes(&missing).is_some());
    }
}
