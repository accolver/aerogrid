"""Opt-in #96 Chrome comparison. No WM, redirect, passive grab or move handler."""

import argparse
from collections import Counter
from contextlib import ExitStack
import os
from pathlib import Path
import secrets
import select
import tempfile
import time

from Xlib import X, Xatom, error
from Xlib.protocol import event

import browser


class StaticDesktop:
    marker = "_X11_FIXTURE_LIFETIME"

    def __init__(self, x):
        self.x = x
        self.root = x.screen().root
        atom = x.intern_atom
        if self.root.get_attributes().all_event_masks & X.SubstructureRedirectMask:
            raise RuntimeError("unexpected window manager")
        # Match the daemon's EWMH name for Chrome's frame policy, not a
        # recognized stacking/tiling WM with different drag behavior.
        check = self.root.create_window(0, 0, 1, 1, 0, X.CopyFromParent, X.InputOnly)
        check.map()
        for w in (check, self.root):
            w.change_property(atom("_NET_SUPPORTING_WM_CHECK"), Xatom.WINDOW, 32, [check.id])
        check.change_property(atom("_NET_WM_NAME"), atom("UTF8_STRING"), 8, b"AeroGridDaemon")
        hints = ["_NET_SUPPORTING_WM_CHECK", "_NET_WM_MOVERESIZE", "_NET_ACTIVE_WINDOW",
                 "_NET_CLIENT_LIST", "_NET_CLIENT_LIST_STACKING", "_GTK_FRAME_EXTENTS",
                 "_NET_WORKAREA", "_NET_WM_NAME", "_NET_SUPPORTED"]
        self.root.change_property(atom("_NET_SUPPORTED"), Xatom.ATOM, 32, list(map(atom, hints)))
        self.root.change_property(atom("_NET_WORKAREA"), Xatom.CARDINAL, 32, [0, 0, 1920, 1080])
        x.sync()

    def prop(self, w, name):
        return browser.property_snapshot(w, self.x.intern_atom(name))

    def clients(self):
        result = []
        normal = self.x.intern_atom("_NET_WM_WINDOW_TYPE_NORMAL")
        for w in self.root.query_tree().children:
            try:
                attrs = w.get_attributes()
                if (attrs.map_state == X.IsViewable and attrs.win_class == X.InputOutput
                        and not attrs.override_redirect
                        and not self.prop(w, "WM_TRANSIENT_FOR")
                        and self.prop(w, "_NET_WM_WINDOW_TYPE")[:1] in ([], [normal])):
                    result.append(w)
            except error.BadWindow:
                continue
        return result

    def place(self, windows, focus):
        # One-shot placement at setup boundaries only. Never retile in
        # response to motion or to the observed _NET_WM_MOVERESIZE.
        atom = self.x.intern_atom
        width = 1920 // len(windows)
        for i, w in enumerate(windows):
            l, r, t, b = self.prop(w, "_GTK_FRAME_EXTENTS") or [0] * 4
            w.configure(x=i * width - l, y=-t, width=width + l + r, height=1080 + t + b)
            if not self.prop(w, self.marker):
                w.change_property(atom(self.marker), Xatom.CARDINAL, 32,
                                  [secrets.randbits(32) for _ in range(4)])
            w.change_property(atom("WM_STATE"), atom("WM_STATE"), 32, [1, 0])
        self.root.change_property(atom("_NET_CLIENT_LIST"), Xatom.WINDOW, 32,
                                  [w.id for w in windows])
        self.root.change_property(atom("_NET_CLIENT_LIST_STACKING"), Xatom.WINDOW, 32,
                                  [w.id for w in self.root.query_tree().children if w in windows])
        self.focus(focus)

    def focus(self, w):
        w.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
        self.root.change_property(self.x.intern_atom("_NET_ACTIVE_WINDOW"), Xatom.WINDOW,
                                  32, [w.id])
        self.x.sync()

    def settle(self, windows, focus, frame, focused):
        # XSync alone cannot drain another client's pending ConfigureWindow
        # requests. Only correct drift during setup, never during drag-back.
        width = 1920 // len(windows)
        expected = [(i * width, 0, width, 1080) for i in range(len(windows))]
        corrections = 0

        def stable():
            nonlocal corrections
            observed = list(map(frame, windows))
            if observed == expected and focused(focus):
                return True
            if corrections < 3:
                print("independent setup correction", observed)
            corrections += 1
            self.place(windows, focus)
            return False

        browser.wait("stable independent setup", stable, samples=3, timeout=2)
        print("setup corrections", corrections)

    def position_released(self, tab):
        # Chrome keeps restoring the pointer-relative origin while dragging.
        # Order the position correction after the browser receives release,
        # not just after the X server processes our XTEST request.
        if self.root.query_pointer().mask & X.Button1Mask:
            raise RuntimeError("cannot place source while held")
        atom = self.x.intern_atom
        ping = atom("_NET_WM_PING")
        protocols = atom("WM_PROTOCOLS")
        if ping not in self.prop(tab, "WM_PROTOCOLS"):
            raise RuntimeError("detached source lacks _NET_WM_PING")
        clock = atom("_X11_FIXTURE_TIME")
        deadline = time.monotonic() + 1
        gone = error.CatchError(error.BadWindow)

        def receive(matches):
            self.x.flush()
            while True:
                for _ in range(self.x.pending_events()):
                    item = self.x.next_event()
                    if item.type == X.DestroyNotify and item.window == tab:
                        raise RuntimeError("source destroyed during release")
                    if matches(item):
                        return item
                if gone.get_error():
                    raise RuntimeError("source vanished during release")
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([self.x], [], [], remaining)[0]:
                    break
            raise RuntimeError("timeout: independent release barrier")

        self.root.change_attributes(event_mask=X.SubstructureNotifyMask | X.PropertyChangeMask)
        try:
            self.root.change_property(clock, Xatom.CARDINAL, 32, [tab.id])
            stamp = receive(lambda e: e.type == X.PropertyNotify and e.window == self.root
                            and e.atom == clock and e.state == X.PropertyNewValue).time
            data = [ping, stamp, tab.id, 0, 0]
            tab.send_event(event.ClientMessage(window=tab, client_type=protocols, data=(32, data)),
                           onerror=gone)
            receive(lambda e: e.type == X.ClientMessage and e.window == self.root
                    and e.client_type == protocols and e.data[0] == 32 and list(e.data[1]) == data)
        finally:
            self.root.change_attributes(event_mask=0)
            self.x.sync()
            for _ in range(self.x.pending_events()):
                self.x.next_event()
        left, _, top, _ = self.prop(tab, "_GTK_FRAME_EXTENTS") or [0] * 4
        tab.configure(x=1280 - left, y=-top)
        self.x.sync()

    def outcome(self, tab, sx, sy):
        move = self.x.intern_atom("_NET_WM_MOVERESIZE")
        results = []
        counts = Counter()

        def probe():
            self.x.sync()
            for _ in range(self.x.pending_events()):
                event = self.x.next_event()
                if getattr(event, "window", None) == tab:
                    counts[type(event).__name__] += 1
                if event.type == X.ClientMessage and event.client_type == move:
                    data = list(event.data[1])
                    print("independent WM moveresize", event.window.id, data)
                    if (event.window != tab or event.data[0] != 32 or data[2] != 8 or data[3] not in (0, 1)
                            or not sx - 24 <= data[0] <= sx or data[1] != sy):
                        raise RuntimeError("unexpected move request")
                    results.append("move")
                elif event.type == X.DestroyNotify and event.window == tab:
                    results.append("destroy")
            if len(results) > 1:
                raise RuntimeError("ambiguous drag outcome")
            return results[0] if results else None

        try:
            return browser.wait("source move request or destruction (otherwise inconclusive)",
                                probe, samples=3)
        finally:
            print("independent source events", tab.id, dict(counts))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("mode", choices=("caption", "late-press", "direct",
                                         "early-held", "direct-short"))
    options = parser.parse_args()
    if not os.getuid():
        parser.error("requires a non-root account")
    options.binary = options.binary.absolute()
    options.browser = "chromium"
    options.require_renderer_sandbox = False
    options.adoption_only = False
    options.merge_source = "late-press" if options.mode == "caption" else options.mode
    with tempfile.TemporaryDirectory() as directory, ExitStack() as resources:
        base = Path(directory)
        x = browser.isolate(resources, base)
        browser.exercise(resources, options, base, x, fixture=StaticDesktop(x))
