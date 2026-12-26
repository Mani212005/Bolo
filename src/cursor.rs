//! Shows the live words at the user's text cursor instead of in the pill.
//!
//! They are only drawn, by the pill's process, in a window of its own that
//! ignores the mouse. The app never gets them, so it cannot send, save or undo
//! them; it gets the final text, once, as before.
//!
//! A thread asks where the cursor is ([`crate::inject::caret`]) while the user
//! speaks. If that is not known when the first words are, they stay in the pill
//! for the whole dictation: words that jump are worse than words in one place.

use crate::daemon::Phase;
use crate::events::{Event, EventHub};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use crate::inject::caret::{Finder, Spot};

/// How often to ask where the cursor is.
const EVERY: Duration = Duration::from_millis(400);
/// An app that takes long to answer is asked less often: at most this part of
/// its time goes to answers.
const SHARE: u32 = 20;
/// How long the keyboard and the mouse must rest before the words come back.
const REST: Duration = Duration::from_millis(150);
/// How often to look whether another app came to the front.
const APPS: Duration = Duration::from_millis(500);

/// Where the words go.
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    #[cfg(target_os = "macos")]
    Cursor(Spot),
    /// The user is typing, clicking or scrolling: nowhere until that is over.
    Moving,
    Pill,
}

impl Place {
    pub fn to_json(&self) -> Value {
        match self {
            #[cfg(target_os = "macos")]
            Place::Cursor(spot) => json!({
                "type": "place",
                "at": "cursor",
                "x": spot.caret.x,
                "y": spot.caret.y,
                "height": spot.caret.h,
                "left": spot.left,
                "right": spot.right,
                "bottom": spot.bottom,
                "pitch": spot.pitch,
                "font_size": spot.font_size,
                "light": spot.light,
                "hint": spot.hint,
            }),
            Place::Moving => json!({ "type": "place", "at": "moving" }),
            Place::Pill => json!({ "type": "place", "at": "pill" }),
        }
    }
}

/// Finds the cursor. A trait so that the thread is tested without real apps.
pub trait Eyes: Send + 'static {
    /// The user may have come to another app; `wanted`: live words are on.
    fn watch(&mut self, wanted: bool);
    fn begin(&mut self);
    /// Where the words can go, and whether that is in the field the dictation
    /// began in; or why they cannot be at the cursor.
    fn look(&mut self) -> Result<(Place, bool), String>;
}

#[cfg(target_os = "macos")]
impl Eyes for Finder {
    fn watch(&mut self, wanted: bool) {
        Finder::watch(self, wanted);
    }
    fn begin(&mut self) {
        Finder::begin(self);
    }
    fn look(&mut self) -> Result<(Place, bool), String> {
        let (spot, began) = Finder::look(self).map_err(|no| format!("{no:?}"))?;
        Ok((Place::Cursor(spot), began))
    }
}

enum Msg {
    Begin,
    /// The first words are here.
    Words,
    Moved,
    End,
    /// Bolo quits: leave the apps as they were, then answer.
    Quit(Sender<()>),
}

/// Handle to the thread; `Cursor::default()` does nothing.
#[derive(Default, Clone)]
pub struct Cursor {
    tx: Option<Sender<Msg>>,
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    /// The words are, or were a moment ago, at the cursor.
    at_cursor: AtomicBool,
    /// `JOINS` and `OVER`. The bits above them count the invalidations.
    paste: AtomicU64,
}

/// What the user pastes now belongs among the words.
const JOINS: u64 = 1;
/// The recording is over: until the next one no look may set `JOINS`, though
/// the words stay at the cursor and the looks go on.
const OVER: u64 = 2;
const INVALIDATION: u64 = 4;

impl State {
    fn snapshot(&self) -> u64 {
        self.paste.load(Ordering::SeqCst)
    }

    fn invalidate(&self) {
        self.paste
            .update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                (old & !JOINS).wrapping_add(INVALIDATION)
            });
    }

    /// The words are no longer at the cursor. True when they were. Says nothing
    /// about the recording: the follower can be late, and the next one running.
    fn clear(&self) -> bool {
        self.invalidate();
        self.at_cursor.swap(false, Ordering::SeqCst)
    }

    fn recording(&self, on: bool) {
        if on {
            self.paste.fetch_and(!OVER, Ordering::SeqCst);
        } else {
            self.paste
                .update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                    (old & !JOINS).wrapping_add(INVALIDATION) | OVER
                });
        }
    }

    fn publish(&self, before: u64, joins: bool) {
        // An invalidated answer must never become visible, even briefly.
        let joins = joins && before & OVER == 0;
        let _ = self.paste.compare_exchange(
            before,
            (before & !JOINS) | if joins { JOINS } else { 0 },
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

impl Cursor {
    pub fn spawn(hub: EventHub) -> Self {
        #[cfg(target_os = "macos")]
        return Self::with(hub, Finder::default());
        #[cfg(not(target_os = "macos"))]
        {
            let _ = hub;
            Self::default()
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn with(hub: EventHub, eyes: impl Eyes) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let cursor = Self {
            tx: Some(tx),
            state: Arc::default(),
        };
        let state = Arc::clone(&cursor.state);
        std::thread::spawn(move || Follower { hub, state, eyes }.run(&rx));
        cursor
    }

    /// Leaves the apps as they were. Waits for that, but not for long.
    pub fn quit(&self) {
        let (done, answer) = crossbeam_channel::bounded(1);
        self.send(Msg::Quit(done));
        let _ = answer.recv_timeout(Duration::from_millis(300));
    }

    fn send(&self, msg: Msg) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(msg);
        }
    }

    /// A dictation with live words begins.
    pub fn begin(&self) {
        self.send(Msg::Begin);
    }

    pub fn first_words(&self) {
        self.send(Msg::Words);
    }

    pub fn phase(&self, phase: Phase) {
        self.state
            .recording(matches!(phase, Phase::Recording | Phase::Paused));
        if phase == Phase::Idle {
            self.send(Msg::End);
        }
    }

    /// The user pressed a key, clicked or scrolled. Runs at every key press.
    pub fn moved(&self) {
        if self.state.at_cursor.load(Ordering::Relaxed) {
            self.send(Msg::Moved);
        }
        // The first lookup can still be in flight before at_cursor is set.
        self.state.invalidate();
    }

    /// Whether what the user pastes now belongs among the words: they are at
    /// the cursor, in the field the dictation began in.
    pub fn takes_paste(&self) -> bool {
        self.state.snapshot() & JOINS != 0
    }

    /// The final text is about to be pasted. True when the words were at the
    /// cursor and have to make way.
    pub fn end(&self) -> bool {
        // Before the follower hears of it: it clears the state as well, and
        // the answer would be that there were no words.
        self.state.recording(false);
        let there = self.state.clear();
        self.send(Msg::End);
        there
    }
}

struct Follower<E> {
    hub: EventHub,
    state: Arc<State>,
    eyes: E,
}

impl<E: Eyes> Follower<E> {
    fn run(&mut self, rx: &Receiver<Msg>) {
        loop {
            match rx.recv_timeout(APPS) {
                Ok(Msg::Begin) => {
                    self.eyes.begin();
                    self.follow(rx);
                    self.state.clear();
                }
                Ok(Msg::Quit(done)) => self.leave(&done),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    let wanted = self.hub.pill().live_words && self.hub.pill_visible();
                    self.eyes.watch(wanted);
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// One dictation, until it ends or its words have to stay in the pill.
    fn follow(&mut self, rx: &Receiver<Msg>) {
        let mut shown = Place::Pill;
        let mut found = false;
        let mut no = String::new();
        loop {
            let asked = Instant::now();
            let before = self.state.snapshot();
            let answer = self.eyes.look();
            if let Err(why) = &answer {
                if *why != no {
                    eprintln!("[cursor]  the words are in the pill: {why}");
                }
            }
            no = answer.as_ref().err().cloned().unwrap_or_default();
            let (place, began) = answer.unwrap_or((Place::Pill, false));
            let took = asked.elapsed();
            // What happened while the app was answering outdates the answer.
            let mut next = rx.try_recv().map_err(|_| RecvTimeoutError::Timeout);
            if next.is_err() {
                if place != Place::Pill {
                    found = true;
                    self.state.at_cursor.store(true, Ordering::SeqCst);
                }
                self.state.publish(before, began && place != Place::Pill);
                self.show(&mut shown, place);
                next = rx.recv_timeout(EVERY.max(took * SHARE));
            }
            loop {
                match next {
                    Err(RecvTimeoutError::Timeout) => break,
                    Ok(Msg::Words) if !found => return,
                    Ok(Msg::Words) => break,
                    Ok(Msg::Moved) => {
                        self.state.invalidate();
                        self.show(&mut shown, Place::Moving);
                        next = rx.recv_timeout(REST);
                    }
                    Ok(Msg::Begin) => {
                        self.eyes.begin();
                        found = false;
                        break;
                    }
                    Ok(Msg::Quit(done)) => return self.leave(&done),
                    Ok(Msg::End) | Err(RecvTimeoutError::Disconnected) => {
                        // Not after `show`: who sees the words go may ask.
                        self.state.clear();
                        return self.show(&mut shown, Place::Pill);
                    }
                }
            }
        }
    }

    fn leave(&mut self, done: &Sender<()>) {
        self.eyes.watch(false);
        let _ = done.send(());
    }

    fn show(&self, shown: &mut Place, place: Place) {
        if *shown != place {
            *shown = place.clone();
            self.hub.publish(Event::Place(place));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PillConfig, PillStyle};
    use crate::events::testing::{connection, next};
    use std::sync::Mutex;

    /// An app whose answer the test sets. `Moving` stands in for a spot, which
    /// only macOS has.
    #[derive(Clone)]
    struct App(Arc<Mutex<(Answer, Duration)>>);
    type Answer = Result<(Place, bool), String>;

    impl App {
        fn says(&self, answer: Answer) {
            self.0.lock().unwrap().0 = answer;
        }
    }

    impl Eyes for App {
        fn watch(&mut self, _: bool) {}
        fn begin(&mut self) {}
        fn look(&mut self) -> Answer {
            let (answer, takes) = self.0.lock().unwrap().clone();
            std::thread::sleep(takes);
            answer
        }
    }

    fn lab(answer: Answer, takes: Duration) -> (Cursor, App, Receiver<Value>) {
        let hub = EventHub::spawn(PillConfig {
            style: PillStyle::Small,
            show_when_idle: true,
            live_words: true,
        });
        let (end, rx) = connection();
        hub.subscribe_pill(end);
        next(&rx);
        let app = App(Arc::new(Mutex::new((answer, takes))));
        (Cursor::with(hub, app.clone()), app, rx)
    }

    fn here(began: bool) -> Answer {
        Ok((Place::Moving, began))
    }

    fn at(rx: &Receiver<Value>) -> Value {
        next(rx)["at"].clone()
    }

    #[test]
    fn a_cursor_known_before_the_first_words_gets_them() {
        let (cursor, _, rx) = lab(here(true), Duration::ZERO);
        assert!(!cursor.takes_paste());
        cursor.begin();
        assert_eq!(at(&rx), "moving");
        cursor.first_words();
        assert!(cursor.takes_paste());
        assert!(cursor.end(), "the words have to make way for the paste");
        assert!(
            !cursor.takes_paste(),
            "at once, not when the words are gone"
        );
        assert_eq!(at(&rx), "pill");
        assert!(!cursor.takes_paste());
        assert!(!cursor.end());
    }

    #[test]
    fn words_that_began_in_the_pill_stay_there() {
        let (cursor, app, rx) = lab(Err("Field".into()), Duration::ZERO);
        cursor.begin();
        cursor.first_words();
        std::thread::sleep(Duration::from_millis(100));
        app.says(here(true));
        std::thread::sleep(EVERY * 2);
        assert!(rx.try_recv().is_err());
        assert!(!cursor.takes_paste() && !cursor.end());
        // The next dictation looks again.
        cursor.begin();
        assert_eq!(at(&rx), "moving");
    }

    #[test]
    fn an_answer_that_comes_after_the_first_words_is_too_late() {
        let (cursor, _, rx) = lab(here(true), Duration::from_millis(200));
        cursor.begin();
        std::thread::sleep(Duration::from_millis(50));
        cursor.first_words();
        std::thread::sleep(Duration::from_millis(900));
        assert!(rx.try_recv().is_err());
        assert!(!cursor.takes_paste());
    }

    #[test]
    fn a_paste_joins_the_words_only_in_the_field_the_user_spoke_into() {
        let (cursor, app, rx) = lab(here(true), Duration::ZERO);
        cursor.begin();
        at(&rx);
        cursor.first_words();
        assert!(cursor.takes_paste());
        app.says(here(false));
        cursor.moved();
        assert!(
            !cursor.takes_paste(),
            "not before the cursor is found again"
        );
        std::thread::sleep(EVERY * 2);
        assert!(!cursor.takes_paste());
        app.says(Err("TextAfter".into()));
        assert_eq!(at(&rx), "pill");
        app.says(here(true));
        assert_eq!(at(&rx), "moving");
        assert!(cursor.takes_paste());
        cursor.phase(Phase::Processing);
        assert!(!cursor.takes_paste(), "the recording is over");
    }

    #[test]
    fn a_paste_goes_to_the_app_until_the_next_recording() {
        let (cursor, _, rx) = lab(here(true), Duration::ZERO);
        cursor.phase(Phase::Recording);
        cursor.begin();
        assert_eq!(at(&rx), "moving");
        cursor.first_words();
        assert!(cursor.takes_paste());
        // The words stay at the cursor meanwhile, so the looks go on.
        cursor.phase(Phase::Processing);
        std::thread::sleep(EVERY * 3);
        assert!(!cursor.takes_paste(), "a later look brought it back");
        // Nor does a dictation that ended before its live words were ready.
        cursor.begin();
        std::thread::sleep(EVERY * 3);
        assert!(!cursor.takes_paste(), "a late start brought it back");
        assert!(cursor.end(), "the words have to make way for the paste");
        cursor.phase(Phase::Idle);
        assert_eq!(at(&rx), "pill");

        cursor.phase(Phase::Recording);
        cursor.begin();
        assert_eq!(at(&rx), "moving");
        std::thread::sleep(EVERY * 3);
        assert!(cursor.takes_paste());
        cursor.phase(Phase::Paused);
        assert!(cursor.takes_paste(), "a pause is not the end");
    }

    #[test]
    fn the_words_always_make_way() {
        let (cursor, _, rx) = lab(here(true), Duration::ZERO);
        for round in 0..500 {
            cursor.phase(Phase::Recording);
            cursor.begin();
            assert_eq!(at(&rx), "moving");
            cursor.first_words();
            cursor.phase(Phase::Processing);
            assert!(cursor.end(), "round {round}: the words would stay");
            assert!(!cursor.takes_paste());
            assert_eq!(at(&rx), "pill");
            assert!(!cursor.end(), "round {round}: they are gone");
            cursor.phase(Phase::Idle);
        }
    }

    #[test]
    fn movement_after_the_queue_check_rejects_the_old_answer() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let cursor = Cursor {
            tx: Some(tx),
            state: Arc::default(),
        };
        cursor.state.at_cursor.store(true, Ordering::SeqCst);
        let before = cursor.state.snapshot();
        assert!(rx.try_recv().is_err());
        cursor.moved();
        // Publish before the follower can consume Moved or correct its answer.
        cursor.state.publish(before, true);
        assert!(!cursor.takes_paste());
        assert!(matches!(rx.try_recv(), Ok(Msg::Moved)));
        cursor.state.publish(cursor.state.snapshot(), true);
        assert!(cursor.takes_paste());
    }

    #[test]
    fn without_live_words_there_is_nothing_to_do() {
        let cursor = Cursor::default();
        cursor.begin();
        cursor.moved();
        assert!(!cursor.takes_paste() && !cursor.end());
    }
}
