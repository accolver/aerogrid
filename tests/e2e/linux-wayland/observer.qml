// Separate KWin script, independent of the bridge and daemon.
import QtQuick
import org.kde.kwin as KWin

Item {
    readonly property string instance: Date.now() + "-" + Math.random()
    property int seq: 0
    property bool seeded: false
    Timer {
        interval: 100
        running: true
        repeat: true
        onTriggered: {
            const windows = []
            const stack = KWin.Workspace.stackingOrder
            for (let i = 0; i < stack.length; i++) {
                const win = stack[i]
                if (!win.caption.startsWith("AeroGridFixture-"))
                    continue
                // Set one deliberately non-default flag once, before the first
                // report. A blanket reset on disconnect must fail the test.
                if (!seeded && win.caption === "AeroGridFixture-1") {
                    win.skipPager = true
                    seeded = true
                }
                const r = win.frameGeometry
                windows.push({
                    id: String(win.internalId), title: win.caption, pid: win.pid,
                    frame: [r.x, r.y, r.width, r.height], minimized: win.minimized,
                    focused: KWin.Workspace.activeWindow === win,
                    flags: [win.skipTaskbar, win.skipSwitcher, win.skipPager]
                })
            }
            const screen = KWin.Workspace.screens[0].geometry
            console.log("AG-FRAMES:" + JSON.stringify({
                screens: KWin.Workspace.screens.length,
                order: Array.from(KWin.Workspace.screenOrder || [], s => s ? s.name : null),
                outputs: Array.from(KWin.Workspace.screens, s => [s.name, s.devicePixelRatio,
                    s.geometry.x, s.geometry.y, s.geometry.width, s.geometry.height]),
                instance: instance, seq: ++seq, windows: windows, area: [screen.x, screen.y, screen.width, screen.height]
            }))
        }
    }
}
