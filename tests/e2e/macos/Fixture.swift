import AppKit

// Only the fault-injection scenario arms this window after observing stable parking.
@MainActor
final class FixtureWindow: NSWindow, NSWindowDelegate {
    private(set) var moves = 0
    private(set) var resizes = 0
    private(set) var entered = 0
    private(set) var exited = 0

    func windowDidMove(_ notification: Notification) { moves += 1 }
    func windowDidResize(_ notification: Notification) { resizes += 1 }
    func windowDidEnterFullScreen(_ notification: Notification) { entered += 1 }
    func windowDidExitFullScreen(_ notification: Notification) { exited += 1 }

    var refuseOrigin = false
    private(set) var refused = 0
    private(set) var refusedAfterExit = 0

    private func recordRefusal() {
        refused += 1
        // Classify at the write itself, not when the 100 ms reporter next runs.
        if FileManager.default.fileExists(atPath: CommandLine.arguments[1] + ".exited") {
            refusedAfterExit += 1
        }
    }

    override func setFrame(_ frameRect: NSRect, display flag: Bool) {
        if refuseOrigin && frameRect.origin != frame.origin {
            recordRefusal()
            return
        }
        super.setFrame(frameRect, display: flag)
    }

    override func setFrameOrigin(_ point: NSPoint) {
        if refuseOrigin && point != frame.origin {
            recordRefusal()
            return
        }
        super.setFrameOrigin(point)
    }
}

// Report actual AppKit frames, independently of the daemon's AX observations.
@main
@MainActor
final class Fixture: NSObject, NSApplicationDelegate {
    private var windows: [FixtureWindow] = []
    private var seq = 0
    private var repositioned = false
    private var sheet: NSWindow?
    private var panel: NSPanel?
    private var popover: NSPopover?
    private var auxiliary = ""

    private func updateAuxiliary() {
        let path = CommandLine.arguments[1] + ".aux"
        let request = (try? String(contentsOfFile: path, encoding: .utf8)) ?? ""
        guard request != auxiliary else { return }
        auxiliary = request
        let parent = windows[0]
        let rect = NSRect(x: 200, y: 200, width: 250, height: 120)
        switch request {
        case "sheet":
            let child = NSWindow(contentRect: rect, styleMask: [.titled], backing: .buffered, defer: true)
            sheet = child
            parent.beginSheet(child)
        case "popover":
            guard let view = parent.contentView else { return }
            let controller = NSViewController()
            controller.view = NSView(frame: rect)
            let child = NSPopover()
            popover = child
            child.contentViewController = controller
            child.contentSize = rect.size
            child.show(relativeTo: NSRect(x: 100, y: 100, width: 20, height: 20),
                       of: view, preferredEdge: .maxY)
        case "panel":
            let child = NSPanel(contentRect: rect, styleMask: [.titled, .utilityWindow, .closable],
                                backing: .buffered, defer: true)
            panel = child
            child.isFloatingPanel = true
            child.orderFront(nil)
        default:
            if let sheet, parent.attachedSheet === sheet { parent.endSheet(sheet) }
            panel?.orderOut(nil)
            popover?.close()
        }
    }

    private static func validateLaunch() {
        guard CommandLine.arguments.count == 2, NSScreen.screens.count == 1 else {
            FileHandle.standardError.write(Data("Fixture requires 1 screen(s) and a report path\n".utf8))
            exit(2)
        }
    }

    static func main() {
        let app = NSApplication.shared
        validateLaunch()
        if CommandLine.arguments.dropFirst().first == "--empty-desktop" {
            guard let windows = CGWindowListCopyWindowInfo(
                    [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
                  ) as? [[String: Any]],
                  !windows.contains(where: { ($0[kCGWindowLayer as String] as? Int) == 0 })
            else { exit(2) }
            return
        }
        let delegate = Fixture()
        app.setActivationPolicy(.regular)
        app.delegate = delegate
        withExtendedLifetime(delegate) { app.run() }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        Self.validateLaunch()
        for index in 0..<2 {
            let window = FixtureWindow(
                contentRect: NSRect(x: 100, y: 100, width: 360, height: 240),
                styleMask: [.titled, .resizable, .closable, .miniaturizable],
                backing: .buffered, defer: false
            )
            window.delegate = window
            window.collectionBehavior.insert(.fullScreenPrimary)
            window.title = "AeroGridFixture-\(index)"
            window.isReleasedWhenClosed = false
            windows.append(window)
            window.makeKeyAndOrderFront(nil)
        }
        NSApp.activate(ignoringOtherApps: true)
        let timer = Timer(timeInterval: 0.1, target: self, selector: #selector(report),
                          userInfo: nil, repeats: true)
        RunLoop.main.add(timer, forMode: .common)
    }

    @objc private func report() {
        guard let screen = NSScreen.screens.first else { return }
        windows[1].refuseOrigin = FileManager.default.fileExists(atPath: CommandLine.arguments[1] + ".refuse")
        // Simulate a user moving a visible control after the manager has quit.
        if !repositioned && FileManager.default.fileExists(atPath: CommandLine.arguments[1] + ".move") {
            repositioned = true
            let control = windows[0]
            let delta: CGFloat = control.frame.midX < screen.frame.midX ? 40 : -40
            control.setFrameOrigin(NSPoint(x: control.frame.minX + delta, y: control.frame.minY))
        }
        // Only the hosted smoke test asks the fixture to withdraw its own window.
        if windows[0].isVisible && FileManager.default.fileExists(atPath: CommandLine.arguments[1] + ".withdraw") {
            windows[0].orderOut(nil)
        }
        // The driver requests a user-style restore only after observing minimize.
        let restore = CommandLine.arguments[1] + ".restore"
        if FileManager.default.fileExists(atPath: restore) {
            for window in windows where window.isMiniaturized {
                window.deminiaturize(nil)
            }
        }
        func rect(_ frame: NSRect) -> [Int] {
            let x = Int(frame.minX.rounded())
            let y = Int((screen.frame.height - frame.maxY).rounded())
            return [x, y, Int(frame.maxX.rounded()) - x,
                    Int((screen.frame.height - frame.minY).rounded()) - y]
        }
        updateAuxiliary()
        seq += 1
        let observations: [[String: Any]] = windows.map { window in
            ["pid": ProcessInfo.processInfo.processIdentifier,
             "moves": window.moves, "resizes": window.resizes,
             "entered": window.entered, "exited": window.exited,
             "fullscreen": window.styleMask.contains(.fullScreen),
             "titleBar": Int((window.frame.height - window.contentLayoutRect.height).rounded()),
             "id": window.windowNumber, "key": window.isKeyWindow && NSApp.isActive,
             "refusing": window.refuseOrigin, "refused": window.refused,
             "refusedAfterExit": window.refusedAfterExit,
             "miniaturized": window.isMiniaturized, "visible": window.isVisible, "frame": rect(window.frame),
             "minimized": window.isMiniaturized || !window.isVisible]
        }
        let snapshot: [String: Any] = [
            "seq": seq, "windows": observations, "area": rect(screen.visibleFrame),
            "auxiliary": [
                "sheet": sheet?.isVisible == true && windows[0].attachedSheet === sheet,
                "popover": popover?.isShown == true,
                "panel": panel?.isVisible == true
            ],
            "panelID": panel?.windowNumber ?? -1
        ]
        do {
            let data = try JSONSerialization.data(withJSONObject: snapshot)
            try data.write(to: URL(fileURLWithPath: CommandLine.arguments[1]), options: .atomic)
        } catch {
            fatalError("Cannot publish native window frames: \(error)")
        }
    }
}
