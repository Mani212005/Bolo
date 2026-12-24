// Drives one TextEdit window through Accessibility for live_e2e.py.
//   textedit place <file name>   moves the window to a known place, prints "x y w h uuid-of-display"
//   textedit read <file name>    prints the text in it
//   textedit front               prints the process id of the app that has the keyboard
//   textedit give <process id>   gives the keyboard to that app
//   textedit close <file name>   closes it
import ApplicationServices
import Cocoa

func value(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var out: CFTypeRef?
    return AXUIElementCopyAttributeValue(element, name as CFString, &out) == .success ? out : nil
}
func find(_ element: AXUIElement, role: String) -> AXUIElement? {
    if value(element, kAXRoleAttribute) as? String == role { return element }
    for child in value(element, kAXChildrenAttribute) as? [AXUIElement] ?? [] {
        if let hit = find(child, role: role) { return hit }
    }
    return nil
}
func textEdit() -> NSRunningApplication? {
    NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.TextEdit").first
}
func window(_ title: String) -> AXUIElement? {
    guard let app = textEdit() else { return nil }
    let windows = value(AXUIElementCreateApplication(app.processIdentifier), kAXWindowsAttribute) as? [AXUIElement] ?? []
    return windows.first { (value($0, kAXTitleAttribute) as? String ?? "").hasPrefix(title) }
}
let arguments = CommandLine.arguments
if arguments[1] == "front" {
    print(NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0)
    exit(0)
}
/// Also brings the app's Space forward, which a full-screen app may hide.
func bringForward(_ pid: pid_t) {
    AXUIElementSetAttributeValue(AXUIElementCreateApplication(pid), kAXFrontmostAttribute as CFString, kCFBooleanTrue)
}
if arguments[1] == "give" {
    bringForward(pid_t(arguments[2])!)
    exit(0)
}
if arguments[1] == "place", let app = textEdit() {
    bringForward(app.processIdentifier)
    Thread.sleep(forTimeInterval: 1)  // the Space slides in
}
guard let target = window((arguments[2] as NSString).deletingPathExtension) else {
    print("no window")
    exit(1)
}
switch arguments[1] {
case "place":
    let screen = NSScreen.screens[0]  // the display with the menu bar: its origin is the same in both systems
    var origin = CGPoint(x: 300, y: 160)
    var size = CGSize(width: 720, height: 420)
    AXUIElementSetAttributeValue(target, kAXSizeAttribute as CFString, AXValueCreate(.cgSize, &size)!)
    AXUIElementSetAttributeValue(target, kAXPositionAttribute as CFString, AXValueCreate(.cgPoint, &origin)!)
    AXUIElementPerformAction(target, kAXRaiseAction as CFString)
    AXValueGetValue(value(target, kAXPositionAttribute) as! AXValue, .cgPoint, &origin)
    AXValueGetValue(value(target, kAXSizeAttribute) as! AXValue, .cgSize, &size)
    let number = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as! NSNumber
    let uuid = CGDisplayCreateUUIDFromDisplayID(number.uint32Value)!.takeRetainedValue()
    // Where the bottom center of the pill goes, as fractions of the visible frame.
    let visible = screen.visibleFrame
    let fx = (origin.x + size.width / 2 - visible.minX) / visible.width
    let fy = (screen.frame.height - (origin.y + size.height) + 24 - visible.minY) / visible.height
    print(Int(origin.x), Int(origin.y), Int(size.width), Int(size.height), CFUUIDCreateString(nil, uuid)!, fx, fy)
case "read":
    print(find(target, role: kAXTextAreaRole).flatMap { value($0, kAXValueAttribute) as? String } ?? "", terminator: "")
case "close":
    AXUIElementPerformAction(value(target, kAXCloseButtonAttribute) as! AXUIElement, kAXPressAction as CFString)
default: exit(2)
}
