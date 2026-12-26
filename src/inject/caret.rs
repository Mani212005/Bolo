//! Where the text cursor is on screen, so that the live words can be drawn
//! there. Only looks: nothing in the app is changed or typed.
//!
//! Accessibility answers this, but not in one way for every app, and some
//! answers are wrong. [`read`] collects them and [`place`] decides, and says no
//! whenever they do not add up: the words then stay in the pill.

use super::focus::{element_attribute, front_pid, keyboard_pid, run_first, AxElement, Cf, CfRef};
use super::restore::macos_pasteboard::app_info;
use std::ffi::{c_void, CStr};

/// A rectangle on screen, in points from the top left of the main screen.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn right(&self) -> f64 {
        self.x + self.w
    }
    fn bottom(&self) -> f64 {
        self.y + self.h
    }
    fn middle(&self) -> f64 {
        self.y + self.h / 2.0
    }
    fn holds(&self, caret: &Rect) -> bool {
        const EDGE: f64 = 2.0;
        (self.x - EDGE..=self.right() + EDGE).contains(&caret.x)
            && (self.y - EDGE..=self.bottom() + EDGE).contains(&caret.middle())
    }
}

/// Where and how to draw the words so that they continue the user's text.
#[derive(Debug, Clone, PartialEq)]
pub struct Spot {
    pub caret: Rect,
    /// Where later lines begin, and where every line has to end.
    pub left: f64,
    pub right: f64,
    /// The words must not go below this.
    pub bottom: f64,
    /// From one line to the next.
    pub pitch: f64,
    pub font_size: f64,
    /// Whether the app writes light text on dark; `None` when it does not say.
    pub light: Option<bool>,
    /// The field is empty and its grey hint has to be covered.
    pub hint: bool,
}

/// Why the words cannot be at the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum No {
    /// No text field has the keyboard, or the app does not say.
    Field,
    Password,
    Terminal,
    /// The words would be drawn over text of the user's.
    TextAfter,
    /// Text is selected, and the paste will replace it.
    Selection,
    /// The app does not say where the cursor is, or its answers disagree.
    Unsure,
    /// Scrolled out of view.
    OutOfView,
}

/// What an app says about the field that has the keyboard.
#[derive(Debug, Clone, Default)]
struct Field {
    password: bool,
    /// Text in a web page (a browser, or an Electron app such as T3 Code).
    web: bool,
    frame: Rect,
    /// The part of the screen the field can be seen through.
    view: Option<Rect>,
    /// UTF-16 units of text, and the selection in the same units.
    length: usize,
    selection: (usize, usize),
    /// The text, read only when it is short enough to be just a hint.
    text: Option<String>,
    /// What follows the cursor in a rich text field of a page. Asked for by
    /// position: such fields do not count line breaks the same way everywhere,
    /// so `selection` and `length` do not belong together.
    after: Option<String>,
    hint: String,
    /// The cursor, asked in two ways.
    by_range: Option<Rect>,
    by_marker: Option<Rect>,
    /// The empty range before the first character, and the first character.
    first: Option<(Rect, Rect)>,
    /// The first thing inside the field, and whether it is a block as wide as
    /// the text can get.
    child: Option<(Rect, bool)>,
    /// Which line the cursor is on, from 0.
    line: Option<usize>,
    font_size: Option<f64>,
    /// Chrome or another browser built on it: they have zoom steps of their own.
    browser: bool,
    /// How far this app's pages are zoomed, once its text has shown that.
    zoom: Option<f64>,
    ink: Option<[f64; 3]>,
}

/// Height of a line of system text per point of font size.
const LINE: f64 = 1.19;
/// No taller character box than this is one line of text.
const TALL: f64 = 1.5;
/// A line of a page with more space than this around its text is a zoomed one.
const SPACED: f64 = 1.9;
/// Less room than this is no use to words.
const NARROW: f64 = 80.0;

fn place(field: &Field) -> Result<Spot, No> {
    if field.password {
        return Err(No::Password);
    }
    if field.selection.1 > 0 {
        return Err(No::Selection);
    }
    let text = field.text.as_deref();
    let empty = field.length == 0
        || text.is_some_and(|text| blank(text) || text.trim() == field.hint.trim());
    if let Some(after) = field.after.as_deref().filter(|_| !empty) {
        if !blank(after) {
            return Err(No::TextAfter);
        }
    } else if !empty && field.length > field.selection.0 {
        let after = text.map(|text| text.encode_utf16().skip(field.selection.0).collect());
        let after: Option<Vec<u16>> = after;
        if !after.is_some_and(|after| blank(&String::from_utf16_lossy(&after))) {
            return Err(No::TextAfter);
        }
    }

    let mut caret = if empty && field.web {
        // Asked for the cursor, browsers answer with the end of the hint. The
        // empty line itself is in the right place.
        field.child.ok_or(No::Unsure)?.0
    } else {
        caret(field)?
    };
    // On an empty line of a page this is the whole line, with the space around
    // the text.
    let whole_line = caret.w > 2.0;
    caret.w = 0.0;
    if !field.frame.holds(&caret) {
        return Err(No::OutOfView);
    }
    if field.view.is_some_and(|view| {
        !view.holds(&caret) || caret.y < view.y - 2.0 || caret.bottom() > view.bottom() + 2.0
    }) {
        return Err(No::OutOfView);
    }

    let measured = (caret.h / LINE * 2.0).round() / 2.0;
    let font_size = match field.font_size {
        // Pages say the size before zooming.
        Some(size) if field.web && whole_line => match field.zoom {
            Some(zoom) => size * zoom,
            None if caret.h <= size * SPACED => size,
            None => return Err(No::Unsure),
        },
        Some(size) if field.web => size * zoom(caret.h, size, field.browser),
        Some(size) if (1.0..=TALL).contains(&(caret.h / size)) => size,
        _ if whole_line => return Err(No::Unsure),
        _ => measured,
    };
    if !(7.0..=72.0).contains(&font_size) || caret.h > font_size * 2.2 {
        return Err(No::Unsure);
    }

    let block = field
        .child
        .filter(|&(_, block)| block)
        .map(|(rect, _)| rect);
    let left = match (empty, block, field.first, field.child) {
        (true, ..) => caret.x,
        (_, Some(block), ..) => block.x,
        (.., Some((_, first)), _) => first.x,
        (.., Some((child, _))) => child.x,
        _ => caret.x,
    };
    let left = left.min(caret.x);
    let right = block
        .map_or(field.frame.right() - (left - field.frame.x), |b| b.right())
        .min(field.frame.right());
    let bottom = field.view.map_or(field.frame.bottom(), |v| {
        v.bottom().min(field.frame.bottom())
    });

    let one_line = block.filter(|b| b.h >= caret.h && b.h <= font_size * 2.2);
    let counted = match (field.first, field.line) {
        (Some((_, first)), Some(line)) if line > 0 => Some((caret.y - first.y) / line as f64)
            .filter(|p| (1.0..=2.2).contains(&(p / font_size))),
        _ => None,
    };
    let pitch = one_line
        .map(|b| b.h)
        .or(counted)
        .unwrap_or(if field.web {
            caret.h.min((LINE * font_size).ceil()) * 1.35
        } else {
            caret.h
        })
        .max(caret.h);

    let rows = ((bottom - (caret.middle() - pitch / 2.0) + 2.0) / pitch).floor();
    if right - left < NARROW || (rows < 2.0 && right - caret.x < NARROW) {
        return Err(No::Unsure);
    }
    Ok(Spot {
        caret,
        left,
        right,
        bottom,
        pitch,
        font_size,
        light: field
            .ink
            .map(|[r, g, b]| 0.3 * r + 0.59 * g + 0.11 * b > 0.5),
        hint: empty && (field.web || !field.hint.trim().is_empty()),
    })
}

/// The zoom of a page whose cursor is `height` tall in text of `size`.
///
/// Heights come in whole points, from the point a line begins in to the one it
/// ends in: up to two too many. Where a point is a pixel, that depends on the
/// line. So a height that fits a page without zoom means just that, and only
/// for others the nearest step is taken, with half a point off.
fn zoom(height: f64, size: f64, browser: bool) -> f64 {
    const BROWSER: [f64; 13] = [
        0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0,
    ];
    /// Half powers of 1.2, as Electron has them.
    const ELECTRON: [f64; 6] = [1.2, 1.315, 1.44, 1.577, 1.728, 1.893];
    let line = LINE * size;
    // The edge of a field that scrolls can cut a point off the cursor's height.
    if (line * 0.92 + 0.5..line + 2.0).contains(&height) {
        return 1.0;
    }
    let taller = (height - 0.5) / line;
    let off = |step: &f64| (step - taller).abs();
    let nearest = |a: f64, b: f64| if off(&b) < off(&a) { b } else { a };
    let electron = ELECTRON.into_iter().filter(|_| !browser);
    BROWSER.into_iter().chain(electron).fold(1.0, nearest)
}

/// The cursor when there is text, or in a field that is not a web page's.
fn caret(field: &Field) -> Result<Rect, No> {
    let real = |r: &Rect| r.h > 4.0 && field.frame.holds(r);
    let by_range = field.by_range.filter(|r| r.h > 4.0).and_then(|r| {
        let down = Rect { y: r.y + r.h, ..r };
        match field.first {
            // AppKit puts an empty range one line too high. The first character
            // of the text shows whether this app does.
            Some((empty, first)) => match first.y - empty.y {
                off if off.abs() <= 2.0 => Some(r),
                off if (off - r.h).abs() <= 2.0 => Some(down),
                _ => None,
            },
            None if field.length == 0 => Some(if real(&r) { r } else { down }),
            None => None,
        }
    });
    let by_range = by_range.filter(real);
    let by_marker = field.by_marker.filter(real);
    match (by_range, by_marker) {
        (Some(a), Some(b)) => {
            let agree = (a.x - b.x).abs() <= 3.0 && (a.middle() - b.middle()).abs() <= 3.0;
            agree.then_some(a).ok_or(No::Unsure)
        }
        (Some(one), None) | (None, Some(one)) => Ok(one),
        // It was asked for and is elsewhere: scrolled away.
        _ if field.by_range.or(field.by_marker).is_some() => Err(No::OutOfView),
        _ => Err(No::Unsure),
    }
}

/// Nothing to see: spaces, line ends, and the invisible marks editors put in.
fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{200b}' | '\u{feff}' | '\u{fffc}' | '\0'))
}

/// Browsers and Electron apps describe their pages only when asked to, with one
/// of these attributes. Only apps this was tried with are asked: some others
/// change how they work, because they take it for a screen reader (VS Code).
const SLEEPERS: [(&str, &CStr); 7] = [
    ("com.t3tools.t3code", c"AXManualAccessibility"),
    ("com.google.Chrome", c"AXEnhancedUserInterface"),
    ("org.chromium.Chromium", c"AXEnhancedUserInterface"),
    ("com.brave.Browser", c"AXEnhancedUserInterface"),
    ("com.microsoft.edgemac", c"AXEnhancedUserInterface"),
    ("company.thebrowser.Browser", c"AXEnhancedUserInterface"),
    ("com.vivaldi.Vivaldi", c"AXEnhancedUserInterface"),
];

/// Finds the cursor again and again.
#[derive(Default)]
pub struct Finder {
    /// The field the dictation began in.
    began: Option<AxElement>,
    /// The field asked last, with what it is seen through.
    field: Option<(AxElement, Vec<AxElement>)>,
    /// The app in front when [`Finder::watch`] looked last.
    front: Option<i32>,
    woken: Option<Woken>,
    /// The zoom last seen, and in which app.
    zoom: Option<(i32, f64)>,
}

/// An app that Bolo made describe its pages, until this is dropped.
struct Woken {
    app: Cf,
    switch: &'static CStr,
}

impl Woken {
    fn new(pid: i32) -> Option<Self> {
        let bundle_id = app_info(pid).0?;
        let &(_, switch) = SLEEPERS.iter().find(|(id, _)| *id == bundle_id)?;
        let app = Cf::new(unsafe { AXUIElementCreateApplication(pid) })?;
        // Already on for another reason, such as VoiceOver: not Bolo's to end.
        let on = attribute(app.0, switch).is_some_and(|v| v.0 == unsafe { kCFBooleanTrue });
        (!on).then(|| {
            set(&app, switch, unsafe { kCFBooleanTrue });
            Self { app, switch }
        })
    }
}

impl Drop for Woken {
    fn drop(&mut self) {
        set(&self.app, self.switch, unsafe { kCFBooleanFalse });
    }
}

impl Finder {
    /// A new dictation: the field it begins in is not known yet.
    pub fn begin(&mut self) {
        self.began = None;
    }

    /// Where the cursor is, and whether it is in the field the dictation began in.
    pub fn look(&mut self) -> Result<(Spot, bool), No> {
        run_first();
        self.watch(true);
        let pid = keyboard_pid().ok_or(No::Field)?;
        let (bundle_id, name) = app_info(pid);
        if super::macos::is_terminal_app(bundle_id.as_deref(), name.as_deref()) {
            return Err(No::Terminal);
        }
        let app = Cf::new(unsafe { AXUIElementCreateApplication(pid) }).ok_or(No::Field)?;
        // An app that hangs must not hold up the words for long.
        unsafe { AXUIElementSetMessagingTimeout(app.0, 0.5) };
        let element = element_attribute(&app, c"AXFocusedUIElement")
            .filter(is_text)
            .ok_or(No::Field)?;
        if self
            .field
            .as_ref()
            .is_none_or(|(known, _)| *known != element)
        {
            let windows = seen_through(&element);
            self.field = Some((element, windows));
        }
        let (element, windows) = self.field.as_ref().ok_or(No::Field)?;
        let mut field = read(element, windows);
        field.browser = SLEEPERS.iter().any(|&(id, switch)| {
            bundle_id.as_deref() == Some(id) && switch == c"AXEnhancedUserInterface"
        });
        field.zoom = self.zoom.filter(|z| z.0 == pid).map(|z| z.1);
        let spot = place(&field)?;
        if let (true, Some(size)) = (field.web, field.font_size) {
            self.zoom = Some((pid, spot.font_size / size));
        }
        let began = self.began.get_or_insert_with(|| element.again());
        Ok((spot, began == element))
    }

    /// Has the app in front describe its pages, if it has to be told to and
    /// `wanted` says so. It begins two seconds after it is told, so this must
    /// not wait for the user to speak. Describing them costs the app some time
    /// at every change, so it ends when the user goes to another app.
    pub fn watch(&mut self, wanted: bool) {
        let front = front_pid().filter(|_| wanted);
        if front != self.front {
            self.front = front;
            self.woken = None;
            self.woken = front.and_then(Woken::new);
        }
    }
}

pub(super) fn is_text(element: &AxElement) -> bool {
    let role = string(element, c"AXRole").unwrap_or_default();
    matches!(
        role.as_str(),
        "AXTextArea" | "AXTextField" | "AXComboBox" | "AXSearchField"
    )
}

/// The scroll areas and the window around an element.
fn seen_through(element: &AxElement) -> Vec<AxElement> {
    let mut found = Vec::new();
    let mut at = element_attribute(&element.0, c"AXParent");
    for _ in 0..60 {
        let Some(parent) = at else { break };
        at = element_attribute(&parent.0, c"AXParent");
        let role = string(&parent, c"AXRole").unwrap_or_default();
        if role == "AXScrollArea" || role == "AXWindow" {
            found.push(parent);
        }
        if role == "AXWindow" {
            break;
        }
    }
    found
}

fn read(element: &AxElement, windows: &[AxElement]) -> Field {
    let password = string(element, c"AXSubrole").as_deref() == Some("AXSecureTextField");
    if password {
        return Field {
            password,
            ..Field::default()
        };
    }
    let view = windows
        .iter()
        .filter_map(|w| rect(attribute(element_ref(w), c"AXFrame")))
        .reduce(|a, b| {
            let (x, y) = (a.x.max(b.x), a.y.max(b.y));
            Rect {
                x,
                y,
                w: a.right().min(b.right()) - x,
                h: a.bottom().min(b.bottom()) - y,
            }
        });
    let of = element_ref(element);
    let hint = string(element, c"AXPlaceholderValue").unwrap_or_default();
    let selection = attribute(of, c"AXSelectedTextRange")
        .and_then(|v| range_of(&v))
        .unwrap_or((0, 0));
    let mut text = None;
    let length = number(attribute(of, c"AXNumberOfCharacters")).unwrap_or_else(|| {
        text = string(element, c"AXValue");
        text.as_ref().map_or(0, |t| t.encode_utf16().count())
    });
    // More than a hint's worth after the cursor is text, whatever it says.
    if text.is_none() && length.saturating_sub(selection.0) <= hint.encode_utf16().count() + 4 {
        text = string(element, c"AXValue");
    }
    let whole = ask(of, c"AXTextMarkerRangeForUIElement", &element.0);
    let bounds = |at: usize, count: usize| {
        let range = range(at, count)?;
        rect(ask(of, c"AXBoundsForRange", &range))
    };
    let marker = attribute(of, c"AXSelectedTextMarkerRange");
    let by_marker = marker
        .as_ref()
        .and_then(|m| rect(ask(of, c"AXBoundsForTextMarkerRange", m)));
    let before = selection.0.checked_sub(1).and_then(|at| range(at, 1));
    let style = before
        .and_then(|r| ask(of, c"AXAttributedStringForRange", &r))
        .or_else(|| {
            let whole = whole.as_ref().filter(|_| length <= 200)?;
            ask(of, c"AXAttributedStringForTextMarkerRange", whole)
        });
    let by_range = bounds(selection.0, 0);
    let after = match (&marker, &whole) {
        // A plain text field of a page knows its cursor by range; its markers
        // are of no use.
        (Some(marker), Some(whole)) if !by_range.is_some_and(|r| r.h > 4.0) => rest(marker, whole)
            .and_then(|rest| ask(of, c"AXStringForTextMarkerRange", &rest))
            .and_then(|text| string_of(&text)),
        _ => None,
    };
    let (font_size, ink) = style.map(|s| style_of(&s)).unwrap_or_default();
    Field {
        password,
        web: marker.is_some(),
        frame: rect(attribute(of, c"AXFrame")).unwrap_or_default(),
        view,
        length,
        selection,
        text,
        after,
        hint,
        by_range,
        by_marker,
        first: (length > 0)
            .then(|| bounds(0, 0).zip(bounds(0, 1)))
            .flatten(),
        child: first_child(element),
        line: number(attribute(of, c"AXInsertionPointLineNumber")),
        font_size,
        browser: false,
        zoom: None,
        ink,
    }
}

/// From the end of one range of a page to the end of another.
fn rest(from: &Cf, to: &Cf) -> Option<Cf> {
    // SAFETY: both are checked to be marker ranges.
    unsafe {
        let kind = AXTextMarkerRangeGetTypeID();
        if CFGetTypeID(from.0) != kind || CFGetTypeID(to.0) != kind {
            return None;
        }
        let start = Cf::new(AXTextMarkerRangeCopyEndMarker(from.0))?;
        let end = Cf::new(AXTextMarkerRangeCopyEndMarker(to.0))?;
        Cf::new(AXTextMarkerRangeCreate(std::ptr::null(), start.0, end.0))
    }
}

/// The first child with a height, and whether it is a block.
fn first_child(element: &AxElement) -> Option<(Rect, bool)> {
    let children = attribute(element_ref(element), c"AXChildren")?;
    // SAFETY: checked to be an array, which keeps its elements while it lives.
    unsafe {
        if CFGetTypeID(children.0) != CFArrayGetTypeID() {
            return None;
        }
        for i in 0..CFArrayGetCount(children.0).min(8) {
            let child = CFArrayGetValueAtIndex(children.0, i);
            if CFGetTypeID(child) != AXUIElementGetTypeID() {
                continue;
            }
            if let Some(frame) = rect(attribute(child, c"AXFrame")).filter(|f| f.h > 8.0) {
                let role = attribute(child, c"AXRole").and_then(|r| string_of(&r));
                return Some((frame, role.as_deref() == Some("AXGroup")));
            }
        }
    }
    None
}

pub(super) fn element_ref(element: &AxElement) -> CfRef {
    element.0 .0
}

impl AxElement {
    fn again(&self) -> Self {
        // SAFETY: retained here, released when the copy is dropped.
        Self(Cf(unsafe { CFRetain(self.0 .0) }))
    }
}

pub(super) fn attribute(of: CfRef, name: &CStr) -> Option<Cf> {
    let name = Cf::string(name)?;
    let mut value: CfRef = std::ptr::null();
    unsafe { AXUIElementCopyAttributeValue(of, name.0, &mut value) };
    Cf::new(value)
}

pub(super) fn ask(of: CfRef, question: &CStr, about: &Cf) -> Option<Cf> {
    let question = Cf::string(question)?;
    let mut value: CfRef = std::ptr::null();
    unsafe { AXUIElementCopyParameterizedAttributeValue(of, question.0, about.0, &mut value) };
    Cf::new(value)
}

fn set(app: &Cf, name: &CStr, value: CfRef) {
    if let Some(name) = Cf::string(name) {
        unsafe { AXUIElementSetAttributeValue(app.0, name.0, value) };
    }
}

pub(super) fn string(element: &AxElement, name: &CStr) -> Option<String> {
    string_of(&attribute(element_ref(element), name)?)
}

pub(super) fn string_of(value: &Cf) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: checked to be a string; the buffer is as long as is said.
    unsafe {
        if CFGetTypeID(value.0) != CFStringGetTypeID() {
            return None;
        }
        let room = CFStringGetLength(value.0) * 4 + 1;
        let mut bytes = vec![0u8; room as usize];
        if CFStringGetCString(value.0, bytes.as_mut_ptr().cast(), room, UTF8) == 0 {
            return None;
        }
        let text = CStr::from_bytes_until_nul(&bytes).ok()?;
        Some(text.to_string_lossy().into_owned())
    }
}

pub(super) fn number(value: Option<Cf>) -> Option<usize> {
    number_of(value?.0).map(|n| n as usize)
}

fn number_of(value: CfRef) -> Option<f64> {
    const DOUBLE: isize = 13;
    let mut out = 0f64;
    // SAFETY: checked to be a number; `out` is the double that is asked for.
    unsafe {
        if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
            return None;
        }
        CFNumberGetValue(value, DOUBLE, (&mut out as *mut f64).cast());
    }
    (out >= 0.0).then_some(out)
}

const AX_RECT: u32 = 3;
const AX_RANGE: u32 = 4;

/// Unpacks an `AXValue` of the given kind.
fn unpack<T: Default>(value: &Cf, kind: u32) -> Option<T> {
    let mut out = T::default();
    // SAFETY: checked to be an AXValue; it refuses any kind but its own.
    let ok = unsafe {
        CFGetTypeID(value.0) == AXValueGetTypeID()
            && AXValueGetValue(value.0, kind, (&mut out as *mut T).cast())
    };
    ok.then_some(out)
}

fn rect(value: Option<Cf>) -> Option<Rect> {
    unpack(&value?, AX_RECT)
}

pub(super) fn range_of(value: &Cf) -> Option<(usize, usize)> {
    let [at, count]: [isize; 2] = unpack(value, AX_RANGE)?;
    Some((at.try_into().ok()?, count.try_into().ok()?))
}

pub(super) fn range(at: usize, count: usize) -> Option<Cf> {
    let range = [at as isize, count as isize];
    Cf::new(unsafe { AXValueCreate(AX_RANGE, range.as_ptr().cast()) })
}

/// Font size and colour of the last character of an attributed string.
fn style_of(text: &Cf) -> (Option<f64>, Option<[f64; 3]>) {
    // SAFETY: each object is checked to be of the kind that is read; all of
    // them live as long as `text`.
    unsafe {
        if CFGetTypeID(text.0) != CFAttributedStringGetTypeID() {
            return (None, None);
        }
        let last = CFAttributedStringGetLength(text.0) - 1;
        let named = |name: &CStr| {
            let name = Cf::string(name)?;
            let value = CFAttributedStringGetAttribute(text.0, last, name.0, std::ptr::null_mut());
            (last >= 0 && !value.is_null()).then_some(value)
        };
        let size = named(c"AXFont")
            .filter(|&font| CFGetTypeID(font) == CFDictionaryGetTypeID())
            .and_then(|font| {
                let key = Cf::string(c"AXFontSize")?;
                number_of(CFDictionaryGetValue(font, key.0))
            });
        let ink = named(c"AXForegroundColor")
            .filter(|&color| CFGetTypeID(color) == CGColorGetTypeID())
            .and_then(|color| {
                let parts = CGColorGetComponents(color);
                match (parts.is_null(), CGColorGetNumberOfComponents(color)) {
                    (false, 1 | 2) => Some([*parts; 3]), // a grey, maybe with alpha
                    (false, 4) => Some([*parts, *parts.add(1), *parts.add(2)]),
                    _ => None,
                }
            });
        (size, ink)
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CfRef;
    static kCFBooleanFalse: CfRef;
    fn CFRetain(cf: CfRef) -> CfRef;
    fn CFGetTypeID(cf: CfRef) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
    fn CFAttributedStringGetTypeID() -> usize;
    fn CFAttributedStringGetLength(text: CfRef) -> isize;
    fn CFAttributedStringGetAttribute(
        text: CfRef,
        at: isize,
        name: CfRef,
        effective: *mut c_void,
    ) -> CfRef;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: CfRef, kind: isize, out: *mut c_void) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetLength(text: CfRef) -> isize;
    fn CFStringGetCString(
        text: CfRef,
        buffer: *mut std::ffi::c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorGetTypeID() -> usize;
    fn CGColorGetComponents(color: CfRef) -> *const f64;
    fn CGColorGetNumberOfComponents(color: CfRef) -> usize;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementCreateApplication(pid: i32) -> CfRef;
    fn AXUIElementSetMessagingTimeout(element: CfRef, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(element: CfRef, attribute: CfRef, value: *mut CfRef) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: CfRef,
        attribute: CfRef,
        parameter: CfRef,
        value: *mut CfRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(element: CfRef, attribute: CfRef, value: CfRef) -> i32;
    fn AXTextMarkerRangeGetTypeID() -> usize;
    fn AXTextMarkerRangeCreate(allocator: *const c_void, start: CfRef, end: CfRef) -> CfRef;
    fn AXTextMarkerRangeCopyEndMarker(range: CfRef) -> CfRef;
    fn AXValueGetTypeID() -> usize;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CfRef;
    fn AXValueGetValue(value: CfRef, kind: u32, out: *mut c_void) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    /// T3 Code's message box with "Hello team, " in it, as measured.
    fn t3() -> Field {
        Field {
            web: true,
            frame: r(261.0, 445.0, 578.0, 54.0),
            view: Some(r(200.0, 92.0, 700.0, 820.0)),
            length: 12,
            selection: (12, 0),
            text: Some("Hello team, ".into()),
            hint: "Ask anything".into(),
            by_range: Some(r(0.0, 956.0, 0.0, 0.0)),
            by_marker: Some(r(342.0, 452.0, 0.0, 17.0)),
            child: Some((r(265.0, 449.0, 570.0, 23.0), true)),
            font_size: Some(14.0),
            ink: Some([0.96, 0.96, 0.96]),
            ..Field::default()
        }
    }

    /// A Mac text view (TextEdit, Notes) with two lines, as measured.
    fn mac() -> Field {
        Field {
            frame: r(281.0, 377.0, 418.0, 178.0),
            length: 80,
            selection: (80, 0),
            text: Some("x".repeat(80)),
            by_range: Some(r(454.3, 377.0, 0.0, 18.0)),
            first: Some((r(286.0, 359.0, 0.0, 18.0), r(286.0, 377.0, 8.0, 18.0))),
            line: Some(1),
            font_size: Some(15.0),
            ink: Some([0.0, 0.0, 0.0]),
            ..Field::default()
        }
    }

    /// What the field with the keyboard in a running app says, without its text.
    #[test]
    #[ignore = "a look at a running app: needs BOLO_CURSOR_PID and Accessibility"]
    fn look_at_an_app() {
        let pid = std::env::var("BOLO_CURSOR_PID").unwrap().parse().unwrap();
        let app = Cf::new(unsafe { AXUIElementCreateApplication(pid) }).unwrap();
        for switch in SLEEPERS
            .iter()
            .filter(|s| Some(s.0) == app_info(pid).0.as_deref())
        {
            set(&app, switch.1, unsafe { kCFBooleanTrue });
        }
        std::thread::sleep(std::time::Duration::from_secs(4));
        let element =
            element_attribute(&app, c"AXFocusedUIElement").expect("nothing has the keyboard");
        println!(
            "text field: {} {:?}",
            is_text(&element),
            string(&element, c"AXRole")
        );
        let windows = seen_through(&element);
        let field = read(&element, &windows);
        println!("{:?}", place(&field));
        println!(
            "{:?}",
            Field {
                text: field
                    .text
                    .as_ref()
                    .map(|t| format!("{} characters", t.len())),
                hint: String::new(),
                after: field
                    .after
                    .as_ref()
                    .map(|t| format!("{} characters", t.len())),
                ..field
            }
        );
    }

    #[test]
    fn words_continue_the_text_of_a_web_page() {
        let spot = place(&t3()).unwrap();
        assert_eq!(spot.caret, r(342.0, 452.0, 0.0, 17.0));
        assert_eq!((spot.left, spot.right, spot.bottom), (265.0, 835.0, 499.0));
        assert_eq!((spot.pitch, spot.font_size), (23.0, 14.0));
        assert_eq!((spot.light, spot.hint), (Some(true), false));
    }

    #[test]
    fn an_empty_web_field_starts_at_its_line_and_covers_the_hint() {
        // The marker names the end of the hint, or the whole field.
        for (text, length) in [("\n", 1), ("Ask anything", 12), ("\u{feff}", 1)] {
            let field = Field {
                text: Some(text.into()),
                length,
                selection: (0, 0),
                by_marker: Some(r(261.0, 445.0, 578.0, 54.0)),
                ..t3()
            };
            let spot = place(&field).unwrap();
            assert_eq!(spot.caret, r(265.0, 449.0, 0.0, 23.0));
            assert_eq!((spot.left, spot.right, spot.hint), (265.0, 835.0, true));
        }
        // Nothing inside to go by.
        let bare = Field {
            text: Some(String::new()),
            length: 0,
            selection: (0, 0),
            child: None,
            ..t3()
        };
        assert_eq!(place(&bare), Err(No::Unsure));
    }

    #[test]
    fn a_mac_text_view_that_answers_one_line_too_high_is_corrected() {
        let spot = place(&mac()).unwrap();
        assert_eq!(spot.caret, r(454.3, 395.0, 0.0, 18.0));
        assert_eq!((spot.left, spot.right, spot.pitch), (286.0, 694.0, 18.0));
        assert_eq!(spot.light, Some(false));

        let empty = Field {
            length: 0,
            selection: (0, 0),
            text: Some(String::new()),
            by_range: Some(r(286.0, 359.0, 0.0, 18.0)),
            first: None,
            font_size: None,
            ink: None,
            ..mac()
        };
        let spot = place(&empty).unwrap();
        assert_eq!(spot.caret.y, 377.0);
        assert_eq!((spot.font_size, spot.light, spot.hint), (15.0, None, false));

        // An app that is off by something else is not understood.
        let odd = Field {
            first: Some((r(286.0, 370.0, 0.0, 18.0), r(286.0, 377.0, 8.0, 18.0))),
            ..mac()
        };
        assert!(place(&odd).is_err());
    }

    #[test]
    fn nothing_is_drawn_over_the_users_text_a_selection_or_a_password() {
        let after = Field {
            selection: (6, 0),
            ..t3()
        };
        assert_eq!(place(&after), Err(No::TextAfter));
        let unread = Field {
            length: 5000,
            text: None,
            ..after
        };
        assert_eq!(place(&unread), Err(No::TextAfter));
        let selected = Field {
            selection: (0, 12),
            ..t3()
        };
        assert_eq!(place(&selected), Err(No::Selection));
        let password = Field {
            password: true,
            ..t3()
        };
        assert_eq!(place(&password), Err(No::Password));
        // Only blank lines follow: nothing to cover.
        let blank_after = Field {
            length: 14,
            text: Some("Hello team, \n\n".into()),
            ..t3()
        };
        assert!(place(&blank_after).is_ok());
    }

    #[test]
    fn a_cursor_out_of_view_or_in_doubt_is_not_used() {
        let scrolled = Field {
            by_marker: Some(r(342.0, 300.0, 0.0, 17.0)),
            ..t3()
        };
        assert_eq!(place(&scrolled), Err(No::OutOfView));
        let page_scrolled = Field {
            view: Some(r(200.0, 92.0, 700.0, 365.0)),
            ..t3()
        };
        assert_eq!(place(&page_scrolled), Err(No::OutOfView));
        let disagree = Field {
            by_range: Some(r(300.0, 452.0, 0.0, 17.0)),
            first: Some((r(265.0, 452.0, 0.0, 17.0), r(265.0, 452.0, 9.0, 17.0))),
            ..t3()
        };
        assert_eq!(place(&disagree), Err(No::Unsure));
        let silent = Field {
            by_range: None,
            by_marker: None,
            ..t3()
        };
        assert_eq!(place(&silent), Err(No::Unsure));
        // The end of the last line that fits.
        let full = Field {
            by_marker: Some(r(800.0, 475.0, 0.0, 17.0)),
            ..t3()
        };
        assert_eq!(place(&full), Err(No::Unsure));
    }

    #[test]
    fn a_new_empty_line_has_the_size_of_the_text_not_of_the_line() {
        let field = Field {
            length: 11,
            selection: (10, 0),
            text: Some("first line\n".into()),
            after: Some("\n".into()),
            by_marker: Some(r(265.0, 472.0, 570.0, 23.0)),
            child: Some((r(265.0, 449.0, 570.0, 46.0), true)),
            ..t3()
        };
        let spot = place(&field).unwrap();
        assert_eq!(spot.caret, r(265.0, 472.0, 0.0, 23.0));
        assert_eq!(spot.font_size, 14.0);
    }

    #[test]
    fn what_follows_the_cursor_counts_not_the_number_of_characters() {
        // T3 Code after 14 line breaks: the cursor is at the very end.
        let end = Field {
            length: 126,
            selection: (112, 0),
            text: Some("x".repeat(126)),
            after: Some(String::new()),
            ..t3()
        };
        assert!(place(&end).is_ok());
        let middle = Field {
            after: Some(" more".into()),
            ..end
        };
        assert_eq!(place(&middle), Err(No::TextAfter));
    }

    #[test]
    fn a_zoomed_page_gets_words_as_large_as_its_text() {
        // T3 Code zoomed by three steps, as measured.
        let zoomed = Field {
            by_marker: Some(r(342.0, 452.0, 0.0, 23.0)),
            child: Some((r(265.0, 449.0, 570.0, 30.0), true)),
            ..t3()
        };
        let spot = place(&zoomed).unwrap();
        assert!((spot.font_size - 18.4).abs() < 0.1, "{}", spot.font_size);
        assert_eq!(spot.pitch, 30.0);

        // An empty field shows only that the line is tall.
        let empty = Field {
            text: Some("\n".into()),
            length: 1,
            selection: (0, 0),
            ..zoomed
        };
        assert_eq!(place(&empty), Err(No::Unsure));
        let known = Field {
            zoom: Some(1.315),
            ..empty
        };
        assert!((place(&known).unwrap().font_size - 18.4).abs() < 0.1);
        // The heights system text of 14 points has at the zooms of Chrome and T3 Code.
        for (height, want) in [
            (15.0, 0.9),
            (16.0, 1.0),
            (17.0, 1.0),
            (19.0, 1.1),
            (20.0, 1.2),
            (21.0, 1.25),
            (23.0, 1.315),
            (25.0, 1.5),
        ] {
            let found = zoom(height, 14.0, false);
            assert!(
                (found - want).abs() <= 0.061,
                "{height}: {found}, not {want}"
            );
        }
    }

    #[test]
    fn a_screen_that_is_not_retina_does_not_change_the_size() {
        // The second line of a page in Chrome, as measured there.
        let second = Field {
            browser: true,
            by_marker: Some(r(323.0, 267.0, 0.0, 18.0)),
            frame: r(231.0, 233.0, 580.0, 66.0),
            view: Some(r(200.0, 92.0, 760.0, 820.0)),
            child: Some((r(241.0, 243.0, 560.0, 46.0), true)),
            ..t3()
        };
        let spot = place(&second).unwrap();
        assert_eq!(spot.font_size, 14.0);
        assert!((spot.pitch - 22.75).abs() < 0.5, "{}", spot.pitch);
        // The heights that text of 14 points has there at the steps of Chrome,
        // each also a point taller.
        for (height, want) in [(17.0, 1.0), (19.0, 1.1), (21.0, 1.25), (24.0, 1.5)] {
            assert_eq!(zoom(height, 14.0, true), want, "{height}");
            assert_eq!(zoom(height + 1.0, 14.0, true), want, "{height} + 1");
        }
    }
}
