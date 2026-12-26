// Real input and window facts for cursor_e2e.py.
//
//   input paste | undo | escape      press Cmd+V, Cmd+Z or Escape
//   input key-paste                  press X, and Cmd+V right after it
//   input zoom | unzoom              press Cmd+= or Cmd+0
//   input click <x> <y>              click there and put the pointer back
//   input scroll <x> <y> <lines>     scroll there and put the pointer back
//   input front [pid]                print the app in front, or bring one there
//   input front-guard <pid> <pid>... kill the first process, and say so, as soon as an app that is
//                                    not one of the others comes to the front
//   input input-guard                say so as soon as the user presses a key or uses the mouse
//   input stray                      post a key press that is not marked as the check's own
//   input frame <pid> [x y w h]       print or set the frame of its focused window
//   input fullscreen <pid> 0|1       leave or enter full screen
//   input support <pid> 0|1          an Electron app's accessibility support
//   input windows <pid>              print "x y w h level" of each of its windows on screen
//   input snap <out.png> <pid>...    picture of the windows of these apps and no others
import Cocoa
import ScreenCaptureKit

let a = CommandLine.arguments
let source = CGEventSource(stateID: .hidSystemState)
/// Every event of the check has this mark; any other is the user's.
let mark: Int64 = 0xB010
source?.userData = mark

func press(_ key: CGKeyCode, _ flags: CGEventFlags) {
    for down in [true, false] {
        let event = CGEvent(keyboardEventSource: source, virtualKey: key, keyDown: down)
        event?.flags = flags
        event?.post(tap: .cghidEventTap)
        usleep(20_000)
    }
}

func move(_ point: CGPoint) {
    CGEvent(mouseEventSource: source, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left)?
        .post(tap: .cghidEventTap)
    usleep(50_000)
}

func at(_ point: CGPoint, _ act: () -> Void) {
    let back = CGEvent(source: nil)?.location ?? .zero
    move(point)
    act()
    usleep(80_000)
    move(back)
}

func say(_ line: String) {
    print(line)
    fflush(stdout)
}

func windows(_ pids: [Int32]) -> [(id: CGWindowID, frame: CGRect, level: Int)] {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
    return list.compactMap {
        guard let pid = $0[kCGWindowOwnerPID as String] as? Int32, pids.contains(pid),
            let id = $0[kCGWindowNumber as String] as? CGWindowID,
            let bounds = $0[kCGWindowBounds as String] as? NSDictionary,
            let frame = CGRect(dictionaryRepresentation: bounds)
        else { return nil }
        return (id, frame, $0[kCGWindowLayer as String] as? Int ?? 0)
    }
}

switch a[1] {
case "paste": press(9, .maskCommand)
case "key-paste":
    press(7, [])
    press(9, .maskCommand)
case "undo": press(6, .maskCommand)
case "zoom": press(24, .maskCommand)
case "unzoom": press(29, .maskCommand)
case "escape": press(53, [])
case "click":
    let point = CGPoint(x: Double(a[2])!, y: Double(a[3])!)
    at(point) {
        for type in [CGEventType.leftMouseDown, .leftMouseUp] {
            CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: point, mouseButton: .left)?
                .post(tap: .cghidEventTap)
            usleep(30_000)
        }
    }
case "scroll":
    at(CGPoint(x: Double(a[2])!, y: Double(a[3])!)) {
        CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 1, wheel1: Int32(a[4])!, wheel2: 0, wheel3: 0)?
            .post(tap: .cghidEventTap)
    }
case "front":
    if a.count > 2 {
        let app = AXUIElementCreateApplication(Int32(a[2])!)
        AXUIElementSetAttributeValue(app, kAXFrontmostAttribute as CFString, kCFBooleanTrue)
    } else {
        print(NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0)
    }
case "support":
    AXUIElementSetAttributeValue(
        AXUIElementCreateApplication(Int32(a[2])!), "AXManualAccessibility" as CFString, (a[3] == "1") as CFBoolean)
case "frame", "fullscreen":
    var found: CFTypeRef?
    AXUIElementCopyAttributeValue(
        AXUIElementCreateApplication(Int32(a[2])!), kAXFocusedWindowAttribute as CFString, &found)
    guard let found = found else { exit(1) }
    let window = found as! AXUIElement
    if a[1] == "fullscreen" {
        AXUIElementSetAttributeValue(window, "AXFullScreen" as CFString, (a[3] == "1") as CFBoolean)
    } else if a.count > 6 {
        var origin = CGPoint(x: Double(a[3])!, y: Double(a[4])!)
        var size = CGSize(width: Double(a[5])!, height: Double(a[6])!)
        AXUIElementSetAttributeValue(window, kAXPositionAttribute as CFString, AXValueCreate(.cgPoint, &origin)!)
        AXUIElementSetAttributeValue(window, kAXSizeAttribute as CFString, AXValueCreate(.cgSize, &size)!)
    } else {
        var frame = CGRect.zero
        var value: CFTypeRef?
        AXUIElementCopyAttributeValue(window, "AXFrame" as CFString, &value)
        if let value = value { AXValueGetValue(value as! AXValue, .cgRect, &frame) }
        print(Int(frame.minX), Int(frame.minY), Int(frame.width), Int(frame.height))
    }
case "front-guard":
    let victim = Int32(a[2])!
    let allowed = a.dropFirst(3).map { Int32($0)! }
    Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { _ in
        let front = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        if !allowed.contains(front) {
            kill(victim, SIGKILL)
            say("another app came to the front")
            exit(0)
        }
    }
    say("guarding")
    RunLoop.main.run()
case "input-guard":
    let kinds: [CGEventType] = [.keyDown, .flagsChanged, .leftMouseDown, .rightMouseDown, .otherMouseDown, .mouseMoved, .leftMouseDragged, .scrollWheel]
    let tap = CGEvent.tapCreate(
        tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly,
        eventsOfInterest: kinds.reduce(0) { $0 | CGEventMask(1) << $1.rawValue },
        callback: { _, type, event, _ in
            if type != .tapDisabledByTimeout && event.getIntegerValueField(.eventSourceUserData) != mark {
                say("the user is at the Mac (event \(type.rawValue))")
                exit(0)
            }
            return Unmanaged.passUnretained(event)
        }, userInfo: nil)
    guard let tap = tap else {
        say("macOS does not let this check see input")
        exit(1)
    }
    CFRunLoopAddSource(CFRunLoopGetMain(), CFMachPortCreateRunLoopSource(nil, tap, 0), .commonModes)
    say("guarding")
    RunLoop.main.run()
case "stray":
    for down in [true, false] {
        CGEvent(keyboardEventSource: nil, virtualKey: 90, keyDown: down)?.post(tap: .cghidEventTap)  // F20
        usleep(50_000)  // gone if the process ends too soon
    }
case "windows":
    for window in windows([Int32(a[2])!]) {
        let f = window.frame
        print(Int(f.minX), Int(f.minY), Int(f.width), Int(f.height), window.level)
    }
case "snap":
    let ids = windows(a.dropFirst(3).map { Int32($0)! }).map { $0.id }
    Task {
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
            let shown = content.windows.filter { ids.contains($0.windowID) }
            // In full screen the title bar is a window of its own, as wide as the page.
            let largest = shown.map { $0.frame }.max { $0.width * $0.height < $1.width * $1.height } ?? .zero
            let config = SCStreamConfiguration()
            config.sourceRect = largest
            (config.width, config.height) = (Int(largest.width * 2), Int(largest.height * 2))
            config.showsCursor = false
            let image = try await SCScreenshotManager.captureImage(
                contentFilter: SCContentFilter(display: content.displays[0], including: shown), configuration: config)
            try NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])!
                .write(to: URL(fileURLWithPath: a[2]))
            exit(0)
        } catch {
            print(error)
            exit(1)
        }
    }
    RunLoop.main.run()
default: exit(2)
}
