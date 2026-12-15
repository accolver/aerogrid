import AppKit

// Report actual AppKit windows and display geometry without querying AeroGrid.
@main @MainActor
final class MultiFixture: NSObject, NSApplicationDelegate {
    private var windows = [NSWindow]()
    private var seq = 0

    static func main() {
        let app = NSApplication.shared
        guard CommandLine.arguments.count == 2, NSScreen.screens.count == 3 else { exit(2) }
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
        let first = screens()[0].visibleFrame
        for i in 0..<2 {
            let window = NSWindow(
                contentRect: NSRect(x: first.minX + 40, y: first.minY + 60, width: 320, height: 240),
                styleMask: [.titled, .resizable, .closable, .miniaturizable],
                backing: .buffered, defer: false)
            window.title = "AeroGrid Multi \(i)"
            window.isReleasedWhenClosed = false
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
            ["id": id(s), "frame": rect(s.frame), "area": rect(s.visibleFrame),
             "scale": s.backingScaleFactor, "main": s === main, "rotation": CGDisplayRotation(id(s)),
             "index": (NSScreen.screens.firstIndex(of: s) ?? -1) + 1]
        }
        let rows: [[String: Any]] = windows.map { w in
            ["pid": ProcessInfo.processInfo.processIdentifier, "id": w.windowNumber,
             "screen": w.screen.map(id) ?? 0, "frame": rect(w.frame),
             "key": w.isKeyWindow && NSApp.isActive, "minimized": w.isMiniaturized || !w.isVisible,
             "titleBar": Int((w.frame.height - w.contentLayoutRect.height).rounded())]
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
