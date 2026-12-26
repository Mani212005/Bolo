//! Whether the words Bolo pasted have arrived in the user's field.
//!
//! Cmd+V only asks an app to read the clipboard, and a busy app does so when it
//! gets to it. Until then the words have to stay on the clipboard: the app would
//! paste whatever has taken their place.

use super::caret::{ask, attribute, element_ref, is_text, number, range, range_of, string};
use super::focus::{self, element_attribute, keyboard_pid, AxElement, Cf, CfRef};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a paste waits to learn what the field holds before it.
const ANSWER: Duration = Duration::from_millis(50);
/// How long an app may take over one question.
const ONE_QUESTION: f32 = 0.5;
/// How much of the text before the cursor is looked at, in UTF-16 units.
const LOOK_BACK: usize = 256;
/// How many of the last letters and digits have to be there.
const TAIL: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// The words end at the cursor.
    Seen,
    /// The field is as it was before Cmd+V.
    Missing,
    /// The app does not say, or the field changed in a way Bolo cannot read.
    Unknown,
}

/// What a field says about itself.
#[derive(Debug, Clone, PartialEq)]
struct Field {
    length: Option<usize>,
    cursor: usize,
    /// The text right before the cursor.
    before: String,
}

/// One paste on its way into the field that has the keyboard.
pub struct Landing {
    field: Option<Arc<Mutex<(AxElement, Field)>>>,
    tail: String,
}

impl Landing {
    /// Call this right before pasting `text`: it notes what the field holds.
    pub fn expect(text: &str) -> Self {
        let tail = tail(text);
        let field = (!tail.is_empty()).then(|| {
            let asked: Receiver<_> = focus::ask(|| {
                let app = Cf::new(unsafe { AXUIElementCreateApplication(keyboard_pid()?) })?;
                unsafe { AXUIElementSetMessagingTimeout(app.0, ONE_QUESTION) };
                let element = element_attribute(&app, c"AXFocusedUIElement").filter(is_text)?;
                unsafe { AXUIElementSetMessagingTimeout(element_ref(&element), ONE_QUESTION) };
                let field = read(&element)?;
                Some((element, field))
            });
            focus::answer(&asked, Instant::now() + ANSWER)
        });
        Self {
            field: field.flatten().map(|field| Arc::new(Mutex::new(field))),
            tail,
        }
    }

    pub fn look(&self) -> Arrival {
        match &self.field {
            Some(field) => look_at(field, &self.tail),
            None => Arrival::Unknown,
        }
    }

    /// Whether the words are there within `limit`. Says no at once when the app
    /// does not describe its field.
    pub fn wait(&self, limit: Duration) -> bool {
        let Some(field) = self.field.clone() else {
            return false;
        };
        let tail = self.tail.clone();
        seen_within(limit, move || look_at(&field, &tail))
    }
}

/// Looks on its own thread: one look at an app that hangs takes seconds, and
/// the next dictation waits for this.
fn seen_within(limit: Duration, look: impl Fn() -> Arrival + Send + 'static) -> bool {
    let end = Instant::now() + limit;
    let seen = focus::ask(move || loop {
        if look() == Arrival::Seen {
            return Some(());
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    });
    focus::answer(&seen, end).is_some()
}

fn look_at(field: &Mutex<(AxElement, Field)>, tail: &str) -> Arrival {
    let field = field.lock().unwrap();
    judge(&field.1, read(&field.0).as_ref(), tail)
}

fn judge(then: &Field, now: Option<&Field>, tail: &str) -> Arrival {
    match now {
        None => Arrival::Unknown,
        // The same words can have been there before.
        Some(now) if now == then => Arrival::Missing,
        Some(now) if letters(&now.before).ends_with(tail) => Arrival::Seen,
        Some(_) => Arrival::Unknown,
    }
}

/// Apps change the spaces, line ends and quotes of what they paste.
fn letters(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn tail(text: &str) -> String {
    let letters: Vec<char> = letters(text).chars().collect();
    letters[letters.len().saturating_sub(TAIL)..]
        .iter()
        .collect()
}

fn read(element: &AxElement) -> Option<Field> {
    if string(element, c"AXSubrole").as_deref() == Some("AXSecureTextField") {
        return None;
    }
    let of = element_ref(element);
    let (cursor, _) = range_of(&attribute(of, c"AXSelectedTextRange")?)?;
    let count = cursor.min(LOOK_BACK);
    let before = match count {
        0 => String::new(),
        _ => range(cursor - count, count)
            .and_then(|range| ask(of, c"AXStringForRange", &range))
            .and_then(|text| super::caret::string_of(&text))
            .or_else(|| {
                let text: Vec<u16> = string(element, c"AXValue")?.encode_utf16().collect();
                Some(String::from_utf16_lossy(text.get(cursor - count..cursor)?))
            })?,
    };
    Some(Field {
        length: number(attribute(of, c"AXNumberOfCharacters")),
        cursor,
        before,
    })
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CfRef;
    fn AXUIElementSetMessagingTimeout(element: CfRef, seconds: f32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(before: &str) -> Field {
        Field {
            length: Some(before.encode_utf16().count()),
            cursor: before.encode_utf16().count(),
            before: before.into(),
        }
    }

    #[test]
    fn only_the_words_themselves_count_as_arrived() {
        let words = "Please look at \"this\" today.";
        let look = |then: &str, now: &str| judge(&field(then), Some(&field(now)), &tail(words));
        assert_eq!(look("Hi, ", "Hi, "), Arrival::Missing);
        assert_eq!(
            look("Hi, ", "Hi, Please look at \"this\" today."),
            Arrival::Seen
        );
        // As a page may write it.
        assert_eq!(
            look("Hi, ", "Hi, Please look\u{a0}at “this” today.\n"),
            Arrival::Seen
        );
        // The old clipboard, or the user typing.
        assert_eq!(look("Hi, ", "Hi, https://example.com"), Arrival::Unknown);
        // Said twice: what was there before is not the second paste.
        assert_eq!(look(words, words), Arrival::Missing);
        assert_eq!(look(words, &words.repeat(2)), Arrival::Seen);
        assert_eq!(judge(&field(""), None, &tail(words)), Arrival::Unknown);
    }

    #[test]
    fn an_app_that_hangs_does_not_hold_up_the_next_dictation() {
        let limit = Duration::from_millis(300);
        let started = Instant::now();
        assert!(!seen_within(limit, || {
            std::thread::sleep(Duration::from_secs(3));
            Arrival::Seen
        }));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(seen_within(limit, || Arrival::Seen));
    }

    #[test]
    fn words_in_any_script_have_a_tail() {
        assert_eq!(
            tail("ठीक है।"),
            "ठीकहै"
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
        );
        assert_eq!(tail("... "), "");
        assert_eq!(tail(&"a".repeat(100)).len(), TAIL);
    }
}
