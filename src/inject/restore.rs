#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardItem {
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    pub items: Vec<ClipboardItem>,
    pub change_count: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreState {
    Idle,
    Snapshotted,
    Pasted {
        expected_change_count: Option<i64>,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))] // the Linux paste uses it
    Restored,
    Skipped,
}

#[derive(Debug, Clone)]
pub struct ClipboardStateMachine {
    state: RestoreState,
    snapshot: Option<ClipboardSnapshot>,
}

impl ClipboardStateMachine {
    pub fn new() -> Self {
        Self {
            state: RestoreState::Idle,
            snapshot: None,
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // the macOS paste loop uses it
    pub fn state(&self) -> RestoreState {
        self.state
    }

    pub fn snapshot(&self) -> Option<&ClipboardSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn record_snapshot(&mut self, snapshot: Option<ClipboardSnapshot>) {
        if let Some(snap) = snapshot {
            if !snap.items.is_empty() {
                self.snapshot = Some(snap);
                self.state = RestoreState::Snapshotted;
                return;
            }
        }
        self.snapshot = None;
        self.state = RestoreState::Skipped;
    }

    pub fn record_paste(&mut self, post_change_count: Option<i64>) {
        if matches!(
            self.state,
            RestoreState::Snapshotted | RestoreState::Pasted { .. }
        ) {
            self.state = RestoreState::Pasted {
                expected_change_count: post_change_count,
            };
        }
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))] // the Linux paste uses it
    pub fn should_restore(&self, current_change_count: Option<i64>) -> bool {
        match self.state {
            RestoreState::Pasted {
                expected_change_count,
            } => match (expected_change_count, current_change_count) {
                (Some(exp), Some(curr)) => exp == curr,
                _ => true,
            },
            _ => false,
        }
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))] // the Linux paste uses it
    pub fn record_restored(&mut self) {
        if matches!(self.state, RestoreState::Pasted { .. }) {
            self.state = RestoreState::Restored;
        }
    }
}

/// The user's clipboard while Bolo's words take its place.
#[derive(Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only macOS says what changed the clipboard
pub struct Waiting {
    pub original: ClipboardSnapshot,
    /// The change count of Bolo's words.
    pub words: Option<i64>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Waiting {
    /// What the user copied last. A dictation right after another finds the
    /// first one's words on the clipboard; those are not the user's.
    pub fn users(
        waiting: &Option<Self>,
        count: Option<i64>,
        snapshot: impl FnOnce() -> Option<ClipboardSnapshot>,
    ) -> Option<ClipboardSnapshot> {
        match waiting {
            Some(it) if it.is_covered(count) => Some(it.original.clone()),
            _ => snapshot(),
        }
    }

    /// The wait for the words with change count `words` is over: what to put
    /// back, unless a later dictation or the user has taken the clipboard.
    pub fn finish(
        waiting: &mut Option<Self>,
        words: Option<i64>,
        count: Option<i64>,
    ) -> Option<ClipboardSnapshot> {
        let ours = waiting.take_if(|it| it.words == words)?;
        ours.is_covered(count).then_some(ours.original)
    }

    /// The text the user copied last; `None` when that was a picture or a file.
    /// `clipboard` reads the clipboard itself, unless Bolo's words are on it.
    pub fn text(
        waiting: &Option<Self>,
        count: Option<i64>,
        clipboard: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let Some(it) = waiting.as_ref().filter(|it| it.is_covered(count)) else {
            return clipboard();
        };
        let text = |item: &&ClipboardItem| item.mime_type == "public.utf8-plain-text";
        let item = it.original.items.iter().find(text)?;
        String::from_utf8(item.data.clone()).ok()
    }

    /// Whether Bolo's words are still on the clipboard.
    fn is_covered(&self, count: Option<i64>) -> bool {
        count.is_some() && self.words == count
    }
}

pub fn snapshot_clipboard() -> Option<ClipboardSnapshot> {
    #[cfg(target_os = "macos")]
    {
        macos_pasteboard::snapshot()
    }
    #[cfg(target_os = "linux")]
    {
        linux_clipboard::snapshot()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

pub fn restore_clipboard(snapshot: &ClipboardSnapshot) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_pasteboard::restore(snapshot)
    }
    #[cfg(target_os = "linux")]
    {
        linux_clipboard::restore(snapshot)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = snapshot;
        false
    }
}

/// Whether the clipboard holds plain text and no file or picture.
pub fn clipboard_is_text() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_pasteboard::is_text()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn get_clipboard_change_count() -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        macos_pasteboard::get_change_count()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
pub mod macos_pasteboard {
    use super::{ClipboardItem, ClipboardSnapshot};
    use std::ffi::{c_void, CStr};
    use std::mem::transmute;

    type Id = *mut c_void;
    type Sel = *mut c_void;

    const NS_UTF8_STRING_ENCODING: usize = 4;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}
    #[link(name = "Foundation", kind = "framework")]
    extern "C" {
        fn objc_getClass(name: *const i8) -> Id;
        fn sel_registerName(name: *const i8) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    /// RAII Objective-C autorelease pool so FFI calls on Rust worker threads
    /// never leak autoreleased AppKit/Foundation objects.
    pub(crate) struct AutoreleasePool(*mut c_void);

    impl AutoreleasePool {
        pub(crate) fn new() -> Self {
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    unsafe fn general_pasteboard() -> Id {
        let cls_pb = objc_getClass(c"NSPasteboard".as_ptr());
        let sel_gen = sel_registerName(c"generalPasteboard".as_ptr());
        let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        msg_send_id(cls_pb, sel_gen)
    }

    /// Allocates an owned `NSString` from arbitrary UTF-8 bytes (handles interior NULs).
    /// Caller must release with `release_obj`.
    unsafe fn new_nsstring(text: &str) -> Id {
        let cls_nsstr = objc_getClass(c"NSString".as_ptr());
        let sel_alloc = sel_registerName(c"alloc".as_ptr());
        let sel_init = sel_registerName(c"initWithBytes:length:encoding:".as_ptr());
        let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let msg_send_init: unsafe extern "C" fn(Id, Sel, *const u8, usize, usize) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let alloc = msg_send_id(cls_nsstr, sel_alloc);
        if alloc.is_null() {
            return std::ptr::null_mut();
        }
        msg_send_init(
            alloc,
            sel_init,
            text.as_ptr(),
            text.len(),
            NS_UTF8_STRING_ENCODING,
        )
    }

    unsafe fn release_obj(obj: Id) {
        if !obj.is_null() {
            let sel_release = sel_registerName(c"release".as_ptr());
            let msg_send_void: unsafe extern "C" fn(Id, Sel) =
                transmute(objc_msgSend as unsafe extern "C" fn());
            msg_send_void(obj, sel_release);
        }
    }

    unsafe fn nsstring_to_rust(obj: Id) -> Option<String> {
        if obj.is_null() {
            return None;
        }
        let sel_utf8 = sel_registerName(c"UTF8String".as_ptr());
        let msg_send_cstr: unsafe extern "C" fn(Id, Sel) -> *const i8 =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let ptr = msg_send_cstr(obj, sel_utf8);
        if ptr.is_null() {
            return None;
        }
        Some(CStr::from_ptr(ptr).to_string_lossy().into_owned())
    }

    /// Reads the current plain-text string from the general pasteboard in-process,
    /// avoiding a `pbpaste` subprocess spawn.
    pub fn get_string() -> Option<String> {
        let _pool = AutoreleasePool::new();
        unsafe {
            let pb = general_pasteboard();
            get_string_from(pb)
        }
    }

    unsafe fn get_string_from(pb: Id) -> Option<String> {
        if pb.is_null() {
            return None;
        }
        let type_ns = new_nsstring("public.utf8-plain-text");
        if type_ns.is_null() {
            return None;
        }
        let sel_str_for_type = sel_registerName(c"stringForType:".as_ptr());
        let msg_send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let nsstr = msg_send_id_arg(pb, sel_str_for_type, type_ns);
        release_obj(type_ns);
        nsstring_to_rust(nsstr)
    }

    /// Writes `text` to the general pasteboard in-process, avoiding a `pbcopy` spawn.
    pub fn set_string(text: &str) -> bool {
        let _pool = AutoreleasePool::new();
        unsafe {
            let pb = general_pasteboard();
            set_string_on(pb, text)
        }
    }

    unsafe fn clear(pb: Id) {
        let sel_clear = sel_registerName(c"clearContents".as_ptr());
        let msg_send_int: unsafe extern "C" fn(Id, Sel) -> isize =
            transmute(objc_msgSend as unsafe extern "C" fn());
        msg_send_int(pb, sel_clear);
    }

    unsafe fn set_string_on(pb: Id, text: &str) -> bool {
        if pb.is_null() {
            return false;
        }
        clear(pb);

        let type_ns = new_nsstring("public.utf8-plain-text");
        let val_ns = new_nsstring(text);
        if type_ns.is_null() || val_ns.is_null() {
            release_obj(type_ns);
            release_obj(val_ns);
            return false;
        }
        let sel_set_str = sel_registerName(c"setString:forType:".as_ptr());
        let msg_send_set: unsafe extern "C" fn(Id, Sel, Id, Id) -> bool =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let ok = msg_send_set(pb, sel_set_str, val_ns, type_ns);
        release_obj(val_ns);
        release_obj(type_ns);
        ok
    }

    /// Writes raw bytes under `uti` (e.g. `"public.png"`) to the general pasteboard
    /// in-process, avoiding an `osascript` spawn.
    pub fn set_data(uti: &str, bytes: &[u8]) -> bool {
        let _pool = AutoreleasePool::new();
        unsafe {
            let pb = general_pasteboard();
            set_data_on(pb, uti, bytes)
        }
    }

    unsafe fn set_data_on(pb: Id, uti: &str, bytes: &[u8]) -> bool {
        if pb.is_null() {
            return false;
        }
        clear(pb);

        let type_ns = new_nsstring(uti);
        if type_ns.is_null() {
            return false;
        }
        let cls_nsdata = objc_getClass(c"NSData".as_ptr());
        let sel_data_bytes = sel_registerName(c"dataWithBytes:length:".as_ptr());
        let msg_send_data: unsafe extern "C" fn(Id, Sel, *const u8, usize) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let data_ns = msg_send_data(cls_nsdata, sel_data_bytes, bytes.as_ptr(), bytes.len());
        if data_ns.is_null() {
            release_obj(type_ns);
            return false;
        }
        let sel_set_data = sel_registerName(c"setData:forType:".as_ptr());
        let msg_send_set: unsafe extern "C" fn(Id, Sel, Id, Id) -> bool =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let ok = msg_send_set(pb, sel_set_data, data_ns, type_ns);
        release_obj(type_ns);
        ok
    }

    /// The frontmost app as `(bundle_id, localized_name, pid)`, in-process and
    /// without spawning `osascript` or `lsappinfo`.
    pub fn frontmost_app() -> (Option<String>, Option<String>, Option<i32>) {
        let Some(pid) = crate::inject::focus::front_pid() else {
            return (None, None, None);
        };
        let (bundle_id, name) = app_info(pid);
        (bundle_id, name, Some(pid))
    }

    /// The bundle identifier and localized name of the app running as `pid`.
    pub fn app_info(pid: i32) -> (Option<String>, Option<String>) {
        let _pool = AutoreleasePool::new();
        unsafe {
            let class = objc_getClass(c"NSRunningApplication".as_ptr());
            if class.is_null() {
                return (None, None);
            }
            let msg_send_pid: unsafe extern "C" fn(Id, Sel, i32) -> Id =
                transmute(objc_msgSend as unsafe extern "C" fn());
            let app = msg_send_pid(
                class,
                sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr()),
                pid,
            );
            if app.is_null() {
                return (None, None);
            }
            let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
                transmute(objc_msgSend as unsafe extern "C" fn());
            let text = |property: &CStr| {
                nsstring_to_rust(msg_send_id(app, sel_registerName(property.as_ptr())))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            };
            (text(c"bundleIdentifier"), text(c"localizedName"))
        }
    }

    /// Whether the general pasteboard holds plain text and no file or picture.
    pub fn is_text() -> bool {
        let _pool = AutoreleasePool::new();
        unsafe { is_text_on(general_pasteboard()) }
    }

    unsafe fn is_text_on(pb: Id) -> bool {
        if pb.is_null() {
            return false;
        }
        let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let msg_send_has: unsafe extern "C" fn(Id, Sel, Id) -> bool =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let types = msg_send_id(pb, sel_registerName(c"types".as_ptr()));
        let has = |uti: &str| {
            let uti = new_nsstring(uti);
            let has = !types.is_null()
                && !uti.is_null()
                && msg_send_has(types, sel_registerName(c"containsObject:".as_ptr()), uti);
            release_obj(uti);
            has
        };
        has("public.utf8-plain-text")
            && !["public.file-url", "public.png", "public.tiff"]
                .iter()
                .any(|uti| has(uti))
    }

    pub fn get_change_count() -> Option<i64> {
        let _pool = AutoreleasePool::new();
        unsafe { change_count_of(general_pasteboard()) }
    }

    unsafe fn change_count_of(pb: Id) -> Option<i64> {
        if pb.is_null() {
            return None;
        }
        let msg_send_int: unsafe extern "C" fn(Id, Sel) -> isize =
            transmute(objc_msgSend as unsafe extern "C" fn());
        Some(msg_send_int(pb, sel_registerName(c"changeCount".as_ptr())) as i64)
    }

    pub fn snapshot() -> Option<ClipboardSnapshot> {
        let _pool = AutoreleasePool::new();
        unsafe { snapshot_of(general_pasteboard()) }
    }

    unsafe fn snapshot_of(pb: Id) -> Option<ClipboardSnapshot> {
        if pb.is_null() {
            return None;
        }

        let change_count = change_count_of(pb);

        let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let sel_items = sel_registerName(c"pasteboardItems".as_ptr());
        let items_arr: Id = msg_send_id(pb, sel_items);
        if items_arr.is_null() {
            return None;
        }

        let sel_count = sel_registerName(c"count".as_ptr());
        let msg_send_uint: unsafe extern "C" fn(Id, Sel) -> usize =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let count: usize = msg_send_uint(items_arr, sel_count);
        if count == 0 {
            return None;
        }

        let sel_obj_at = sel_registerName(c"objectAtIndex:".as_ptr());
        let sel_types = sel_registerName(c"types".as_ptr());
        let sel_data_for_type = sel_registerName(c"dataForType:".as_ptr());
        let sel_length = sel_registerName(c"length".as_ptr());
        let sel_bytes = sel_registerName(c"bytes".as_ptr());

        let msg_send_obj_at: unsafe extern "C" fn(Id, Sel, usize) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let msg_send_id_arg: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let msg_send_bytes: unsafe extern "C" fn(Id, Sel) -> *const u8 =
            transmute(objc_msgSend as unsafe extern "C" fn());

        let mut captured_items = Vec::new();

        for i in 0..count {
            let item: Id = msg_send_obj_at(items_arr, sel_obj_at, i);
            if item.is_null() {
                continue;
            }

            let types_arr: Id = msg_send_id(item, sel_types);
            if types_arr.is_null() {
                continue;
            }

            let types_count: usize = msg_send_uint(types_arr, sel_count);

            for j in 0..types_count {
                let type_obj: Id = msg_send_obj_at(types_arr, sel_obj_at, j);
                let Some(mime_type) = nsstring_to_rust(type_obj) else {
                    continue;
                };

                let data_obj: Id = msg_send_id_arg(item, sel_data_for_type, type_obj);
                if data_obj.is_null() {
                    continue;
                }

                let len: usize = msg_send_uint(data_obj, sel_length);
                if len == 0 {
                    continue;
                }

                let bytes_ptr: *const u8 = msg_send_bytes(data_obj, sel_bytes);
                if bytes_ptr.is_null() {
                    continue;
                }

                let data = std::slice::from_raw_parts(bytes_ptr, len).to_vec();
                captured_items.push(ClipboardItem { mime_type, data });
            }
        }

        if captured_items.is_empty() {
            None
        } else {
            Some(ClipboardSnapshot {
                items: captured_items,
                change_count,
            })
        }
    }

    pub fn restore(snapshot: &ClipboardSnapshot) -> bool {
        let _pool = AutoreleasePool::new();
        unsafe { restore_to(general_pasteboard(), snapshot) }
    }

    unsafe fn restore_to(pb: Id, snapshot: &ClipboardSnapshot) -> bool {
        if pb.is_null() {
            return false;
        }

        let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        clear(pb);

        let cls_item = objc_getClass(c"NSPasteboardItem".as_ptr());
        let cls_nsdata = objc_getClass(c"NSData".as_ptr());

        let sel_alloc = sel_registerName(c"alloc".as_ptr());
        let sel_init = sel_registerName(c"init".as_ptr());
        let sel_data_bytes = sel_registerName(c"dataWithBytes:length:".as_ptr());
        let sel_set_data = sel_registerName(c"setData:forType:".as_ptr());

        let item_alloc = msg_send_id(cls_item, sel_alloc);
        let pb_item: Id = msg_send_id(item_alloc, sel_init);

        let msg_send_data: unsafe extern "C" fn(Id, Sel, *const u8, usize) -> Id =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let msg_send_set_data: unsafe extern "C" fn(Id, Sel, Id, Id) -> bool =
            transmute(objc_msgSend as unsafe extern "C" fn());

        for item in &snapshot.items {
            let type_nsstr = new_nsstring(&item.mime_type);
            if type_nsstr.is_null() {
                continue;
            }

            let data_ns: Id = msg_send_data(
                cls_nsdata,
                sel_data_bytes,
                item.data.as_ptr(),
                item.data.len(),
            );

            msg_send_set_data(pb_item, sel_set_data, data_ns, type_nsstr);
            release_obj(type_nsstr);
        }

        let cls_arr = objc_getClass(c"NSMutableArray".as_ptr());
        let sel_arr = sel_registerName(c"array".as_ptr());
        let arr: Id = msg_send_id(cls_arr, sel_arr);

        let sel_add = sel_registerName(c"addObject:".as_ptr());
        let msg_send_add: unsafe extern "C" fn(Id, Sel, Id) =
            transmute(objc_msgSend as unsafe extern "C" fn());
        msg_send_add(arr, sel_add, pb_item);

        let sel_write = sel_registerName(c"writeObjects:".as_ptr());
        let msg_send_write: unsafe extern "C" fn(Id, Sel, Id) -> bool =
            transmute(objc_msgSend as unsafe extern "C" fn());
        let ok: bool = msg_send_write(pb, sel_write, arr);
        release_obj(pb_item);

        ok
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::Command;

        /// A pasteboard of its own, so no test touches the user's clipboard.
        struct Scratch(Id);

        impl Scratch {
            fn new() -> Self {
                unsafe {
                    let msg_send_id: unsafe extern "C" fn(Id, Sel) -> Id =
                        transmute(objc_msgSend as unsafe extern "C" fn());
                    let pb = msg_send_id(
                        objc_getClass(c"NSPasteboard".as_ptr()),
                        sel_registerName(c"pasteboardWithUniqueName".as_ptr()),
                    );
                    assert!(!pb.is_null());
                    Self(pb)
                }
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                unsafe {
                    let msg_send_void: unsafe extern "C" fn(Id, Sel) =
                        transmute(objc_msgSend as unsafe extern "C" fn());
                    msg_send_void(self.0, sel_registerName(c"releaseGlobally".as_ptr()));
                }
            }
        }

        /// The data of type `uti`, if the snapshot has it.
        fn data<'a>(snapshot: &'a ClipboardSnapshot, uti: &str) -> Option<&'a [u8]> {
            let item = snapshot.items.iter().find(|item| item.mime_type == uti);
            item.map(|item| &item.data[..])
        }

        #[test]
        fn the_clipboard_comes_back_after_a_paste() {
            const TEXT: &str = "public.utf8-plain-text";
            let _pool = AutoreleasePool::new();
            let pb = Scratch::new();
            let text = "Hello caf\u{e9} \u{1f642}\nline 2";
            let png = b"\x89PNG\r\n\x1a\nfake\0data";
            unsafe {
                assert!(set_string_on(pb.0, text));
                let copied = snapshot_of(pb.0).unwrap();
                assert_eq!(data(&copied, TEXT), Some(text.as_bytes()));
                assert!(set_string_on(pb.0, "dictated"));
                assert_ne!(change_count_of(pb.0), copied.change_count);
                assert_eq!(get_string_from(pb.0).as_deref(), Some("dictated"));
                assert!(restore_to(pb.0, &copied));
                assert_eq!(get_string_from(pb.0).as_deref(), Some(text));
                assert!(is_text_on(pb.0));

                assert!(set_data_on(pb.0, "public.png", png));
                let copied = snapshot_of(pb.0).unwrap();
                assert_eq!(data(&copied, "public.png"), Some(&png[..]));
                assert!(set_string_on(pb.0, "dictated"));
                assert!(restore_to(pb.0, &copied));
                let restored = snapshot_of(pb.0).unwrap();
                assert_eq!(data(&restored, "public.png"), Some(&png[..]));
                assert_eq!(get_string_from(pb.0), None);
                assert!(!is_text_on(pb.0));
            }
        }

        /// The frontmost app as macOS's own `lsappinfo` tells it.
        fn front_from_lsappinfo() -> (Option<String>, Option<String>, Option<i32>) {
            let ask = |args: &[&str]| {
                let out = Command::new("/usr/bin/lsappinfo").args(args).output();
                String::from_utf8(out.unwrap().stdout).unwrap()
            };
            let front = ask(&["front"]);
            let told = ask(&["info", "-only", "bundleid,name,pid", front.trim()]);
            // macOS 15 answers `"CFBundleIdentifier"="com.apple.finder"`,
            // `"LSDisplayName"="Finder"` and `"pid"=339`. macOS 27 answers
            // `"Finder" ASN:0x0-0x25025:`, `bundleID="com.apple.finder"` and
            // `pid = 817`.
            let quoted = |before: &str| {
                let text = told.split_once(before)?.1.strip_prefix('"')?;
                Some(text.split_once('"')?.0.to_string())
            };
            let pid = ["\"pid\"=", "pid = "].iter().find_map(|before| {
                let digits = told.split_once(before)?.1;
                digits
                    .split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()
            });
            (
                quoted("\"CFBundleIdentifier\"=").or_else(|| quoted("bundleID=")),
                quoted("\"LSDisplayName\"=").or_else(|| quoted("")),
                pid,
            )
        }

        #[test]
        fn frontmost_app_is_the_one_macos_names() {
            // Asked on both sides, because somebody may be switching apps.
            let (ours, theirs) = (0..20)
                .find_map(|_| {
                    let before = front_from_lsappinfo();
                    let ours = frontmost_app();
                    (front_from_lsappinfo() == before).then_some((ours, before))
                })
                .expect("the frontmost app kept changing");
            assert!(
                theirs.2.is_some(),
                "no app is in front, so this proves nothing"
            );
            assert_eq!(ours, theirs);
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux_clipboard {
    use super::{ClipboardItem, ClipboardSnapshot};
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn snapshot() -> Option<ClipboardSnapshot> {
        if let Ok(output) = Command::new("wl-paste").arg("--list-types").output() {
            if output.status.success() {
                let types_str = String::from_utf8_lossy(&output.stdout);
                let types: Vec<&str> = types_str
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();

                let mut items = Vec::new();
                for t in types {
                    if let Ok(out) = Command::new("wl-paste").args(["--type", t]).output() {
                        if out.status.success() && !out.stdout.is_empty() {
                            items.push(ClipboardItem {
                                mime_type: t.to_string(),
                                data: out.stdout,
                            });
                        }
                    }
                }

                if !items.is_empty() {
                    return Some(ClipboardSnapshot {
                        items,
                        change_count: None,
                    });
                }
            }
        }

        if let Ok(output) = Command::new("xclip")
            .args(["-selection", "clipboard", "-o"])
            .output()
        {
            if output.status.success() && !output.stdout.is_empty() {
                return Some(ClipboardSnapshot {
                    items: vec![ClipboardItem {
                        mime_type: "text/plain".to_string(),
                        data: output.stdout,
                    }],
                    change_count: None,
                });
            }
        }

        None
    }

    pub fn restore(snapshot: &ClipboardSnapshot) -> bool {
        let mut restored = false;
        for item in &snapshot.items {
            let wl_res = Command::new("timeout")
                .arg("3")
                .args(["wl-copy", "--type", &item.mime_type])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .and_then(|mut child| {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(&item.data);
                    }
                    child.wait()
                });

            if let Ok(status) = wl_res {
                if status.success() {
                    restored = true;
                    continue;
                }
            }

            let x_res = Command::new("timeout")
                .arg("2")
                .args([
                    "xclip",
                    "-selection",
                    "clipboard",
                    "-target",
                    &item.mime_type,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .and_then(|mut child| {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(&item.data);
                    }
                    child.wait()
                });

            if let Ok(status) = x_res {
                if status.success() {
                    restored = true;
                    continue;
                }
            }
        }
        restored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_on_their_way_are_never_taken_for_the_users_copy() {
        let words = || Some("the last dictation".to_string());
        let waiting = |mime_type: &str| {
            Some(Waiting {
                original: ClipboardSnapshot {
                    items: vec![ClipboardItem {
                        mime_type: mime_type.into(),
                        data: b"mine".to_vec(),
                    }],
                    change_count: None,
                },
                words: Some(5),
            })
        };
        let text = waiting("public.utf8-plain-text");
        assert_eq!(Waiting::text(&text, Some(5), words).unwrap(), "mine");
        let picture = waiting("public.png");
        assert_eq!(Waiting::text(&picture, Some(5), words), None);
        // The user copied something since, or nothing is waiting.
        let new = || Some("new".to_string());
        assert_eq!(Waiting::text(&picture, Some(6), new).unwrap(), "new");
        assert_eq!(Waiting::text(&None, Some(6), new).unwrap(), "new");
    }

    #[test]
    fn a_dictation_right_after_another_gives_back_the_users_own_copy() {
        let copy = |text: &str| ClipboardSnapshot {
            items: vec![ClipboardItem {
                mime_type: "public.utf8-plain-text".into(),
                data: text.into(),
            }],
            change_count: None,
        };
        let pasted = |words| Waiting {
            original: copy("mine"),
            words: Some(words),
        };
        let unasked = || panic!("the clipboard holds the first dictation");

        // The second dictation comes before the first has given it back.
        let mut waiting = Some(pasted(5));
        let original = Waiting::users(&waiting, Some(5), unasked).unwrap();
        assert_eq!(original, copy("mine"));
        waiting = Some(Waiting {
            original,
            words: Some(6),
        });
        assert_eq!(Waiting::finish(&mut waiting, Some(5), Some(6)), None);
        assert_eq!(
            Waiting::finish(&mut waiting, Some(6), Some(6)),
            Some(copy("mine"))
        );
        assert!(waiting.is_none());

        // The user copies something meanwhile: that stays, and is the one to
        // give back after the next dictation.
        let mut waiting = Some(pasted(5));
        assert_eq!(Waiting::finish(&mut waiting, Some(5), Some(7)), None);
        assert!(waiting.is_none());
        let waiting = Some(pasted(5));
        let new = Waiting::users(&waiting, Some(7), || Some(copy("new")));
        assert_eq!(new, Some(copy("new")));
    }

    #[test]
    fn test_clipboard_state_machine_flow() {
        let mut sm = ClipboardStateMachine::new();
        assert_eq!(sm.state(), RestoreState::Idle);

        // Record empty snapshot -> Skipped
        sm.record_snapshot(None);
        assert_eq!(sm.state(), RestoreState::Skipped);
        assert!(!sm.should_restore(Some(1)));

        // Record valid snapshot
        let dummy_snap = ClipboardSnapshot {
            items: vec![ClipboardItem {
                mime_type: "text/plain".to_string(),
                data: b"hello".to_vec(),
            }],
            change_count: Some(10),
        };
        sm.record_snapshot(Some(dummy_snap));
        assert_eq!(sm.state(), RestoreState::Snapshotted);

        // After paste, change count becomes 11
        sm.record_paste(Some(11));
        assert_eq!(
            sm.state(),
            RestoreState::Pasted {
                expected_change_count: Some(11)
            }
        );

        // Check matching change count -> should restore
        assert!(sm.should_restore(Some(11)));

        // Check mismatched change count (e.g. user copied new data) -> should not restore
        assert!(!sm.should_restore(Some(12)));

        // Complete restore
        sm.record_restored();
        assert_eq!(sm.state(), RestoreState::Restored);
    }
}
