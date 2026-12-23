import AppKit

// Report actual AppKit windows and display geometry without querying AeroGrid.
@main @MainActor
final class MultiFixture: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private var moveCounts = [Int: Int]()

    func windowWillMove(_ notification: Notification) {
        if let window = notification.object as? NSWindow {
            moveCounts[window.windowNumber, default: 0] += 1
        }
    }

    private var windows = [NSWindow]()
    private var seq = 0
    private var labels = [NSTextField]()
    private let prompt = URL(fileURLWithPath: CommandLine.arguments[1])
        .deletingLastPathComponent().appendingPathComponent("prompt")

    private static func validateLaunch(_ displays: [NSScreen]) {
        guard CommandLine.arguments.count == 2, displays.count == 3 else {
            FileHandle.standardError.write(Data("Fixture requires 3 screen(s) and a report path\n".utf8))
            exit(2)
        }
    }

    static func main() {
        let app = NSApplication.shared
        validateLaunch(NSScreen.screens)
        if CommandLine.arguments[1] == "--empty-desktop" {
            guard let rows = CGWindowListCopyWindowInfo(
                [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
            ) as? [[String: Any]], !rows.contains(where: { ($0[kCGWindowLayer as String] as? Int) == 0 })
            else { exit(2) }
            return
        }
        let delegate = MultiFixture()
        app.setActivationPolicy(.regular)
        app.delegate = delegate
        withExtendedLifetime(delegate) { app.run() }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let ordered = screens()
        Self.validateLaunch(ordered)
        let first = ordered[0].visibleFrame
        for i in 0..<2 {
            let window = NSWindow(
                contentRect: NSRect(x: first.minX + 40, y: first.minY + 60, width: 320, height: 240),
                styleMask: [.titled, .resizable, .closable, .miniaturizable],
                backing: .buffered, defer: false)
            window.title = "AeroGrid Multi \(i)"
            window.isReleasedWhenClosed = false
            if FileManager.default.fileExists(atPath: prompt.path) {
                let label = NSTextField(labelWithString: "Preparing the unplug test")
                label.font = NSFont.systemFont(ofSize: 20)
                label.frame = NSRect(x: 15, y: 55, width: 640, height: 55)
                window.contentView?.addSubview(label)
                labels.append(label)
            }
            window.delegate = self
            windows.append(window)
            window.makeKeyAndOrderFront(nil)
        }
        NSApp.activate(ignoringOtherApps: true)
        let timer = Timer(timeInterval: 0.1, target: self, selector: #selector(report),
                          userInfo: nil, repeats: true)
        RunLoop.main.add(timer, forMode: .common)
    }

    private func id(_ screen: NSScreen) -> UInt32 {
        guard let number = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber
        else { exit(3) }
        return number.uint32Value
    }

    private func screens() -> [NSScreen] {
        NSScreen.screens.sorted {
            ($0.frame.minX, -$0.frame.maxY, String(id($0))) < ($1.frame.minX, -$1.frame.maxY, String(id($1)))
        }
    }

    @objc private func report() {
        let ordered = screens()
        guard let main = ordered.first(where: { CGDisplayIsMain(id($0)) != 0 }) else { return }
        func rect(_ r: NSRect) -> [Int] {
            let x = Int(r.minX.rounded())
            let y = Int((main.frame.maxY - r.maxY).rounded())
            return [x, y, Int(r.maxX.rounded()) - x, Int((main.frame.maxY - r.minY).rounded()) - y]
        }
        let displays: [[String: Any]] = ordered.map { s in
            ["id": id(s), "builtin": CGDisplayIsBuiltin(id(s)) != 0, "frame": rect(s.frame), "area": rect(s.visibleFrame),
             "scale": s.backingScaleFactor, "main": s === main, "rotation": CGDisplayRotation(id(s)),
             "index": (NSScreen.screens.firstIndex(of: s) ?? -1) + 1]
        }
        let rows: [[String: Any]] = windows.map { w in
            ["pid": ProcessInfo.processInfo.processIdentifier, "id": w.windowNumber,
             "screen": w.screen.map(id) ?? 0, "frame": rect(w.frame),
             "miniaturized": w.isMiniaturized, "key": w.isKeyWindow && NSApp.isActive, "minimized": w.isMiniaturized || !w.isVisible,
             "moveCount": moveCounts[w.windowNumber, default: 0],
             "mouseDown": NSEvent.pressedMouseButtons & 1 != 0,
             "titleBar": Int((w.frame.height - w.contentLayoutRect.height).rounded())]
        }
        if !labels.isEmpty, let message = try? String(contentsOf: prompt, encoding: .utf8) {
            for (label, window) in zip(labels, windows) {
                let index = (ordered.firstIndex(where: { id($0) == window.screen.map(id) }) ?? -1) + 1
                let text = "Screen \(index)   •   \(message)"
                if label.stringValue != text { label.stringValue = text }
            }
        }
        seq += 1
        let snapshot: [String: Any] = ["seq": seq, "windows": rows, "displays": displays,
                                        "area": rect(ordered[0].visibleFrame)]
        do {
            let data = try JSONSerialization.data(withJSONObject: snapshot)
            try data.write(to: URL(fileURLWithPath: CommandLine.arguments[1]), options: .atomic)
        } catch { exit(4) }
    }
}
