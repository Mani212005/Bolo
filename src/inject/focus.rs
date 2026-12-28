//! Which window has the user's keyboard, so a dictation is pasted only where
//! the user was speaking.
//!
//! The daemon notes the window when a recording stops ([`Focus::now`]) and
//! asks whether it is still the one right before each Cmd+V
//! ([`Focus::check`]). Three questions make up an answer:
//!
//! 1. Which app is in front? `NSWorkspace.frontmostApplication` cannot say: it
//!    only changes while the process runs a main run loop, which the daemon
//!    does not, so it keeps naming the first app it ever saw. The window
//!    server's own front process is always current.
//! 2. Which app has the keyboard? A panel such as Spotlight takes it while
//!    another app stays in front.
//! 3. Which of that app's windows is focused? Accessibility knows. An app
//!    that does not answer is recognised by its on-screen windows instead.
//!
//! Questions 2 and 3 wait on other apps, so they run on their own threads.
//! Noting the window holds up nothing, and a check gives up on them after
//! [`LIMIT`]. Only one that would refuse the paste for want of an answer asks
//! again, for at most [`PATIENCE`].

use std::cell::OnceCell;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

pub(crate) type CfRef = *const c_void;

/// How long a check waits for the apps to answer.
const ANSWER: Duration = Duration::from_micros(2500);
/// The longest a check may take when it lets the paste go ahead at once.
const LIMIT: Duration = Duration::from_micros(4000);
/// How long it waits the second time, when the first left it unsure and the
/// alternative is not to paste at all.
const PATIENCE: Duration = Duration::from_millis(50);
/// How soon after the recording stopped the window must have been named. The
/// first question to an app can take 50 ms. A later answer may already be
/// about a window the user switched to.
const NOTED_WITHIN: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusCheck {
    /// The keyboard is still in the window the user was speaking into.
    Same,
    /// Another app, or another window of the same app, has it now.
    Changed,
    /// macOS did not say. The paste must not go ahead: text that waits on the
    /// clipboard costs one keystroke, text in the wrong window may be sent.
    Unknown,
}

/// What identifies a focused window. Generic so the rules are tested without
/// real windows.
#[derive(Debug)]
struct Seen<W> {
    /// The app in front.
    front: i32,
    /// The app with the keyboard: `front`, or the owner of a panel over it.
    owner: i32,
    /// The owner's focused window, when it answered.
    window: Option<W>,
    screen: Screen,
}

/// The ids of the windows on screen.
#[derive(Debug, Default, Clone)]
struct Screen {
    /// The owner's, front to back, without the menus and tooltips that float
    /// over them. All of them for an app that only has a panel.
    own: Vec<u32>,
    others: Vec<u32>,
}

/// The answers to one check; `None` is no answer.
struct Answers<W> {
    front: Option<i32>,
    keyboard: Option<i32>,
    window: Option<W>,
}

impl<W: PartialEq> Seen<W> {
    fn compare(&self, now: Answers<W>, screen: impl FnOnce() -> Option<Screen>) -> FocusCheck {
        let screen = std::cell::LazyCell::new(screen);
        match now.front {
            None => return FocusCheck::Unknown,
            Some(front) if front != self.front => return FocusCheck::Changed,
            Some(_) => {}
        }
        match now.keyboard {
            Some(keyboard) if keyboard != self.owner => return FocusCheck::Changed,
            // The app in front never changed, so only an answer can tell
            // whether the panel the user spoke into is still open.
            None if self.owner != self.front => return FocusCheck::Unknown,
            // A panel that just opened can be too slow to say it has the
            // keyboard, but it cannot open without a window.
            None => {
                let known = |id: &u32| self.screen.others.contains(id);
                match &*screen {
                    Some(screen) if screen.others.iter().all(known) => {}
                    _ => return FocusCheck::Unknown,
                }
            }
            Some(_) => {}
        }
        let same = match (&self.window, now.window) {
            (Some(then), Some(now)) => *then == now,
            _ => match &*screen {
                Some(screen) if !screen.own.is_empty() && !self.screen.own.is_empty() => {
                    screen.own == self.screen.own
                }
                _ => return FocusCheck::Unknown,
            },
        };
        if same {
            FocusCheck::Same
        } else {
            FocusCheck::Changed
        }
    }
}

/// The window that had the keyboard at one moment.
#[derive(Debug)]
pub struct Focus {
    asked: Instant,
    answer: Receiver<Seen<AxElement>>,
    seen: OnceCell<Option<Seen<AxElement>>>,
}

impl Focus {
    /// Notes the window that has the keyboard now, or `None` when macOS does
    /// not name an app in front.
    pub fn now() -> Option<Self> {
        let asked = Instant::now();
        let front = front_pid()?;
        Some(Self {
            asked,
            answer: ask(move || note(front, asked)),
            seen: OnceCell::new(),
        })
    }

    fn seen(&self) -> Option<&Seen<AxElement>> {
        self.seen
            .get_or_init(|| answer(&self.answer, self.asked + NOTED_WITHIN))
            .as_ref()
    }

    /// Whether the keyboard is still in this window.
    pub fn check(&self) -> FocusCheck {
        let Some(seen) = self.seen() else {
            return FocusCheck::Unknown;
        };
        run_first();
        let (quick, sure) = Self::ask_all(seen, ANSWER, LIMIT);
        if sure || quick == FocusCheck::Same {
            return quick;
        }
        // The Mac is too busy to answer in time. Before giving up on the paste,
        // a wait nobody notices is worth it.
        Self::ask_all(seen, PATIENCE, PATIENCE).0
    }

    /// One round of questions, and whether every app answered.
    fn ask_all(seen: &Seen<AxElement>, wait: Duration, limit: Duration) -> (FocusCheck, bool) {
        let started = Instant::now();
        let owner = seen.owner;
        let front = ask(front_pid);
        let keyboard = ask(keyboard_pid);
        let window = ask(move || focused_window(owner));
        // Rarely needed, but then there is no time left to start it.
        let screen = ask(move || windows_on_screen(owner));
        let front = answer(&front, started + wait);
        if front.is_some_and(|front| front != seen.front) {
            return (FocusCheck::Changed, true);
        }
        let now = Answers {
            front,
            window: answer(&window, started + wait),
            keyboard: answer(&keyboard, started + wait),
        };
        let sure = front.is_some() && now.window.is_some() && now.keyboard.is_some();
        (seen.compare(now, || answer(&screen, started + limit)), sure)
    }

    /// The app that owns the window.
    pub fn app(&self) -> Option<crate::vocab::ActiveApp> {
        let (bundle_id, name) = super::restore::macos_pasteboard::app_info(self.seen()?.owner);
        (bundle_id.is_some() || name.is_some())
            .then_some(crate::vocab::ActiveApp { name, bundle_id })
    }

    /// The first question of each kind is slow while macOS sets up the
    /// connections. Asking when a recording starts keeps that off the paste.
    pub fn prewarm() {
        std::thread::spawn(|| Self::now().and_then(|focus| focus.app()));
    }
}

/// Names the window with the keyboard while `front` is the app in front.
fn note(front: i32, asked: Instant) -> Option<Seen<AxElement>> {
    let owner = keyboard_pid().unwrap_or(front);
    let window = focused_window(owner);
    let screen = windows_on_screen(owner).unwrap_or_default();
    // Too late, or about another app: no answer rather than a wrong one.
    (asked.elapsed() < NOTED_WITHIN && front_pid() == Some(front)).then_some(Seen {
        front,
        owner,
        window,
        screen,
    })
}

/// Asks on its own thread, so an app that is slow to answer holds up nothing.
pub(super) fn ask<T: Send + 'static>(
    question: impl FnOnce() -> Option<T> + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("bolo-focus".into())
        .spawn(move || {
            run_first();
            if let Some(found) = question() {
                let _ = tx.send(found);
            }
        });
    rx
}

/// The user is waiting for this thread: a busy Mac should run it before
/// background work, or a check of 0.2 ms can take 10.
pub(super) fn run_first() {
    const USER_INTERACTIVE: u32 = 0x21;
    unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) };
}

pub(super) fn answer<T>(rx: &Receiver<T>, deadline: Instant) -> Option<T> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

/// Whether macOS lets Bolo press Cmd+V for the user. Without it the key events
/// are dropped silently. Asks nothing of the user and reads the current grant.
pub fn may_paste() -> bool {
    unsafe { AXIsProcessTrusted() || CGPreflightPostEventAccess() }
}

#[repr(C)]
#[derive(Default)]
struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

/// The process id of the app in front, live from the window server.
///
/// `GetFrontProcess` is deprecated, so it is looked up at run time: a macOS
/// release that drops it makes every window unknown rather than stopping Bolo
/// from launching.
pub fn front_pid() -> Option<i32> {
    type GetFront = unsafe extern "C" fn(*mut ProcessSerialNumber) -> i32;
    type GetPid = unsafe extern "C" fn(*const ProcessSerialNumber, *mut i32) -> i32;
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    unsafe {
        let get_front = dlsym(RTLD_DEFAULT, c"GetFrontProcess".as_ptr());
        let get_pid = dlsym(RTLD_DEFAULT, c"GetProcessPID".as_ptr());
        if get_front.is_null() || get_pid.is_null() {
            return None;
        }
        // SAFETY: both have had these signatures since Mac OS X 10.0.
        let get_front: GetFront = std::mem::transmute(get_front);
        let get_pid: GetPid = std::mem::transmute(get_pid);
        let mut psn = ProcessSerialNumber::default();
        let mut pid = 0;
        (get_front(&mut psn) == 0 && get_pid(&psn, &mut pid) == 0 && pid > 0).then_some(pid)
    }
}

/// An owned Core Foundation reference.
#[derive(Debug)]
pub(crate) struct Cf(pub(crate) CfRef);

// SAFETY: Core Foundation objects are reference counted atomically, and an
// AXUIElement is an immutable token that any thread may use.
unsafe impl Send for Cf {}

impl Cf {
    pub(super) fn new(created: CfRef) -> Option<Self> {
        // Not `then_some`: that would build, and so release, a null reference.
        (!created.is_null()).then(|| Self(created))
    }

    pub(crate) fn string(s: &std::ffi::CStr) -> Option<Self> {
        const UTF8: u32 = 0x0800_0100;
        Self::new(unsafe { CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), UTF8) })
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

/// An accessibility element. Two references to the same window are equal.
#[derive(Debug)]
pub(super) struct AxElement(pub(super) Cf);

impl PartialEq for AxElement {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0 .0, other.0 .0) != 0 }
    }
}

/// Copies an element attribute. The error code is not enough to go by: for an
/// app without a focused control macOS returns both "no value" and the value.
pub(super) fn element_attribute(of: &Cf, name: &std::ffi::CStr) -> Option<AxElement> {
    let name = Cf::string(name)?;
    let mut value: CfRef = std::ptr::null();
    unsafe { AXUIElementCopyAttributeValue(of.0, name.0, &mut value) };
    let value = Cf::new(value)?;
    (unsafe { CFGetTypeID(value.0) == AXUIElementGetTypeID() }).then_some(AxElement(value))
}

fn focused_window(pid: i32) -> Option<AxElement> {
    let app = Cf::new(unsafe { AXUIElementCreateApplication(pid) })?;
    element_attribute(&app, c"AXFocusedWindow")
}

/// The app that has the keyboard. No timeout is set here: on the system-wide
/// element it would apply to every accessibility call of the process.
pub(super) fn keyboard_pid() -> Option<i32> {
    let system = Cf::new(unsafe { AXUIElementCreateSystemWide() })?;
    let app = element_attribute(&system, c"AXFocusedApplication")?;
    let mut pid = 0;
    (unsafe { AXUIElementGetPid(app.0 .0, &mut pid) } == 0 && pid > 0).then_some(pid)
}

/// The windows on screen, as seen by `owner`. Needs no permission and no
/// answer from any app.
fn windows_on_screen(owner: i32) -> Option<Screen> {
    const ON_SCREEN_ONLY: u32 = 1;
    let list = Cf::new(unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0) })?;
    let number = |entry: CfRef, key: CfRef| -> i64 {
        const SINT64: isize = 4;
        let mut out = 0i64;
        unsafe {
            let value = CFDictionaryGetValue(entry, key);
            if !value.is_null() {
                CFNumberGetValue(value, SINT64, &mut out as *mut i64 as *mut c_void);
            }
        }
        out
    };
    let count = unsafe { CFArrayGetCount(list.0) };
    let mut own = Vec::new();
    let mut others = Vec::new();
    for i in 0..count {
        let (id, layer, pid) = unsafe {
            let entry = CFArrayGetValueAtIndex(list.0, i);
            (
                number(entry, kCGWindowNumber) as u32,
                number(entry, kCGWindowLayer),
                number(entry, kCGWindowOwnerPID),
            )
        };
        if pid == i64::from(owner) {
            own.push((id, layer));
        } else {
            others.push(id);
        }
    }
    let ordinary = own.iter().any(|&(_, layer)| layer == 0);
    own.retain(|&(_, layer)| layer == 0 || !ordinary);
    Some(Screen {
        own: own.into_iter().map(|(id, _)| id).collect(),
        others,
    })
}

extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub(crate) fn CFRelease(cf: CfRef);
    fn CFEqual(a: CfRef, b: CfRef) -> u8;
    fn CFGetTypeID(cf: CfRef) -> usize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        text: *const std::ffi::c_char,
        encoding: u32,
    ) -> CfRef;
    fn CFArrayGetCount(array: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
    fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
    fn CFNumberGetValue(number: CfRef, kind: isize, out: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGWindowListCopyWindowInfo(options: u32, relative_to: u32) -> CfRef;
    static kCGWindowOwnerPID: CfRef;
    static kCGWindowNumber: CfRef;
    static kCGWindowLayer: CfRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementCreateApplication(pid: i32) -> CfRef;
    pub(crate) fn AXUIElementCreateSystemWide() -> CfRef;
    fn AXUIElementGetPid(element: CfRef, pid: *mut i32) -> i32;
    pub(crate) fn AXUIElementCopyAttributeValue(
        element: CfRef,
        attribute: CfRef,
        value: *mut CfRef,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDITOR: i32 = 100;
    const CHAT: i32 = 200;
    const SPOTLIGHT: i32 = 300;

    /// Speaking into window "draft" of the editor.
    fn speaking() -> Seen<&'static str> {
        Seen {
            front: EDITOR,
            owner: EDITOR,
            window: Some("draft"),
            screen: on_screen(&[7, 8], &[1, 2]).unwrap(),
        }
    }

    fn on_screen(own: &[u32], others: &[u32]) -> Option<Screen> {
        Some(Screen {
            own: own.to_vec(),
            others: others.to_vec(),
        })
    }

    fn now(
        front: Option<i32>,
        keyboard: Option<i32>,
        window: Option<&'static str>,
    ) -> Answers<&'static str> {
        Answers {
            front,
            keyboard,
            window,
        }
    }

    fn unasked() -> Option<Screen> {
        panic!("every app answered; the screen is not needed")
    }

    #[test]
    fn the_same_window_is_the_same() {
        let now = now(Some(EDITOR), Some(EDITOR), Some("draft"));
        assert_eq!(speaking().compare(now, unasked), FocusCheck::Same);
    }

    #[test]
    fn another_app_or_another_window_of_the_same_app_is_a_change() {
        let app = now(Some(CHAT), Some(CHAT), Some("draft"));
        assert_eq!(speaking().compare(app, unasked), FocusCheck::Changed);
        let window = now(Some(EDITOR), Some(EDITOR), Some("notes"));
        assert_eq!(speaking().compare(window, unasked), FocusCheck::Changed);
    }

    #[test]
    fn a_panel_that_takes_the_keyboard_is_a_change() {
        // Spotlight: the editor stays in front with its window focused.
        let panel = now(Some(EDITOR), Some(SPOTLIGHT), Some("draft"));
        assert_eq!(speaking().compare(panel, unasked), FocusCheck::Changed);
    }

    #[test]
    fn a_panel_too_slow_to_answer_still_stops_the_paste() {
        let silent = || now(Some(EDITOR), None, Some("draft"));
        let check = |screen| speaking().compare(silent(), || screen);
        assert_eq!(check(on_screen(&[7, 8], &[3, 1, 2])), FocusCheck::Unknown);
        assert_eq!(check(None), FocusCheck::Unknown);
        // Nothing opened, so nothing can have taken the keyboard.
        assert_eq!(check(on_screen(&[7, 8], &[2, 1])), FocusCheck::Same);
        assert_eq!(check(on_screen(&[7, 8], &[1])), FocusCheck::Same);
    }

    #[test]
    fn a_panel_the_user_spoke_into_must_still_have_the_keyboard() {
        let panel = Seen {
            owner: SPOTLIGHT,
            window: Some("search"),
            ..speaking()
        };
        let open = now(Some(EDITOR), Some(SPOTLIGHT), Some("search"));
        assert_eq!(panel.compare(open, unasked), FocusCheck::Same);
        let closed = now(Some(EDITOR), Some(EDITOR), Some("search"));
        assert_eq!(panel.compare(closed, unasked), FocusCheck::Changed);
        let silent = now(Some(EDITOR), None, Some("search"));
        assert_eq!(panel.compare(silent, unasked), FocusCheck::Unknown);
    }

    #[test]
    fn a_silent_app_is_recognised_by_its_windows() {
        let silent = || now(Some(EDITOR), Some(EDITOR), None);
        let check = |own| speaking().compare(silent(), || on_screen(own, &[1, 2]));
        assert_eq!(check(&[7, 8]), FocusCheck::Same);
        // Another of its windows came to the front.
        assert_eq!(check(&[8, 7]), FocusCheck::Changed);
        // It was silent when the recording stopped and answers now.
        let unnamed = Seen {
            window: None,
            ..speaking()
        };
        let answered = now(Some(EDITOR), Some(EDITOR), Some("draft"));
        assert_eq!(
            unnamed.compare(answered, || on_screen(&[7, 8], &[1, 2])),
            FocusCheck::Same
        );
    }

    #[test]
    fn a_window_nothing_can_name_is_unknown() {
        let silent = || now(Some(EDITOR), Some(EDITOR), None);
        assert_eq!(speaking().compare(silent(), || None), FocusCheck::Unknown);
        assert_eq!(
            speaking().compare(silent(), || on_screen(&[], &[1, 2])),
            FocusCheck::Unknown
        );
        let blank = Seen {
            window: None,
            screen: Screen::default(),
            ..speaking()
        };
        assert_eq!(
            blank.compare(silent(), || on_screen(&[7, 8], &[1, 2])),
            FocusCheck::Unknown
        );
        let no_front = now(None, Some(EDITOR), Some("draft"));
        assert_eq!(speaking().compare(no_front, unasked), FocusCheck::Unknown);
    }

    #[test]
    fn an_app_that_names_no_window_is_no_answer() {
        assert!(Cf::new(std::ptr::null()).is_none());
        // No process has this id, so accessibility has nothing to say.
        assert_eq!(focused_window(i32::MAX), None);
    }

    #[test]
    fn a_silent_app_cannot_hold_up_a_check() {
        let started = Instant::now();
        let hung = ask(|| {
            std::thread::sleep(Duration::from_secs(2));
            Some(())
        });
        assert_eq!(answer(&hung, started + ANSWER), None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
