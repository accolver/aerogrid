"""Private Xvfb merge timing, isolation, readiness and properties (#96, #111, #114, #120)."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, redirect_stdout
import io
import json
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from Xlib import X, XK, Xatom, display, error
from Xlib.ext import xtest
from Xlib.protocol import event

import browser
from browser_independent import StaticDesktop
from browser import isolate, property_snapshot


class DocumentLifecycle(unittest.TestCase):
    def test_direct_pages_only(self):
        for engine, mode, name, enabled in (
            ("chromium", "direct", "blank-A", True),
            ("chromium", "direct", "blank-B", False),
            ("chromium", "direct-short", "blank-A", False),
            ("chromium", "single", "blank-A", False),
            ("firefox", "direct", "blank-A", False),
        ):
            with self.subTest(engine=engine, mode=mode, name=name), \
                    tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
                profile = Path(directory) / name
                args = SimpleNamespace(browser=engine, merge_source=mode, binary="/bin/true")
                child = browser.launch(stack, args, profile)
                self.assertEqual(child.wait(timeout=3), 0)
                self.assertEqual("--enable-logging=stderr" in child.args, enabled)
                for page in profile.glob("*.html"):
                    self.assertEqual("requestAnimationFrame" in page.read_text(), enabled)

    def test_private_report(self):
        output = io.StringIO()
        with redirect_stdout(output), ExitStack() as stack:
            writer, tag = browser.lifecycle_channel(stack)
            for message in ("original frame1 32", "merge visible 56", "merge private 9",
                            "merge frame2 -3", "merge focus 9999999", "merge blur 2 private"):
                writer.write(f'[1:INFO:CONSOLE(3)] "{tag} {message}", source: private (3)\n'.encode())
            writer.write(b'private\n[1:INFO:CONSOLE:3] "wrong merge hidden 8", source: private\n')
            writer.write(f'[1:INFO:CONSOLE:3] "{tag} merge pagehide 4"'.encode())
        self.assertEqual(json.loads(output.getvalue().removeprefix("document lifecycle ")),
                         dict(status="sampled", events=[["original", "frame1", 32],
                                                        ["merge", "visible", 56]]))

    def test_bounded_teardown(self):
        output = io.StringIO()
        with self.assertRaisesRegex(RuntimeError, "selection failed"), \
                redirect_stdout(output), ExitStack() as stack:
            writer, tag = browser.lifecycle_channel(stack)
            writer.write(f'[1:INFO:CONSOLE:3] "{tag} merge start 1", source: private\n'.encode())
            # F_SEAL_GROW can reject a write crossing EOF without a partial write.
            remaining = 256 * 1024 - writer.tell()
            self.assertEqual(writer.write(b"x" * remaining), remaining)
            with self.assertRaises(OSError):
                writer.write(b"x")
            raise RuntimeError("selection failed")
        self.assertTrue(writer.closed)
        self.assertEqual(json.loads(output.getvalue().removeprefix("document lifecycle ")),
                         dict(status="capped", events=[["merge", "start", 1]]))

    def test_event_limit(self):
        output = io.StringIO()
        with redirect_stdout(output), ExitStack() as stack:
            writer, tag = browser.lifecycle_channel(stack)
            for ms in range(65):
                writer.write(f'[1:INFO:CONSOLE:3] "{tag} original focus {ms}", source: private\n'.encode())
        self.assertEqual(json.loads(output.getvalue().removeprefix("document lifecycle ")),
                         dict(status="capped", events=[["original", "focus", ms] for ms in range(64)]))


class IndependentDesktop(unittest.TestCase):
    def test_release_before_final_position(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            desktop = StaticDesktop(x)
            client = display.Display()
            stack.callback(client.close)
            root = client.screen().root
            tab = root.create_window(0, 576, 500, 700, 0, X.CopyFromParent,
                                     event_mask=X.ButtonPressMask | X.ButtonReleaseMask)
            other = root.create_window(0, 0, 100, 100, 0, X.CopyFromParent)
            protocols = client.intern_atom("WM_PROTOCOLS")
            ping = client.intern_atom("_NET_WM_PING")
            active = client.intern_atom("_NET_ACTIVE_WINDOW")
            tab.change_property(client.intern_atom("_GTK_FRAME_EXTENTS"), Xatom.CARDINAL,
                                32, [3, 4, 5, 6])
            tab.map()
            other.map()
            other.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
            root.change_property(active, Xatom.WINDOW, 32, [other.id])
            client.sync()
            source = x.create_resource_object("window", tab.id)
            with self.assertRaisesRegex(RuntimeError, "lacks _NET_WM_PING"):
                desktop.position_released(source)
            tab.change_property(protocols, Xatom.ATOM, 32, [ping])
            client.sync()

            def next_event():
                if not client.pending_events() and not select.select([client], [], [], 2)[0]:
                    self.fail("missing X11 event")
                return client.next_event()

            def reply(valid):
                request = next_event()
                self.assertEqual((request.window, request.client_type), (tab, protocols))
                self.assertEqual(request.data[0], 32)
                data = list(request.data[1])
                self.assertEqual((data[0], data[2]), (ping, tab.id))
                self.assertEqual(data[3:], [0, 0])
                self.assertNotEqual(data[1], X.CurrentTime)
                before = tab.get_geometry()
                self.assertEqual((before.x, before.y), (0, 576))
                if valid:
                    # The client's last configure must precede fixture placement.
                    tab.configure(x=1, y=576)
                else:
                    data[2] = other.id
                root.send_event(event.ClientMessage(window=root, client_type=protocols,
                                                    data=(32, data)),
                                event_mask=X.SubstructureNotifyMask | X.SubstructureRedirectMask)
                client.sync()

            xtest.fake_input(x, X.MotionNotify, x=419, y=597)
            xtest.fake_input(x, X.ButtonPress, 1)
            x.sync()
            with self.assertRaisesRegex(RuntimeError, "held"):
                desktop.position_released(source)
            xtest.fake_input(x, X.ButtonRelease, 1)
            x.sync()
            self.assertEqual(next_event().type, X.ButtonPress)
            self.assertEqual(next_event().type, X.ButtonRelease)
            with ThreadPoolExecutor(max_workers=1) as pool:
                for valid in (False, True):
                    responder = pool.submit(reply, valid)
                    try:
                        if valid:
                            desktop.position_released(source)
                        else:
                            with self.assertRaisesRegex(RuntimeError, "timeout: independent release"):
                                desktop.position_released(source)
                    finally:
                        responder.result()
                    self.assertEqual(root.get_attributes().all_event_masks, 0)
                    self.assertEqual(x.pending_events(), 0)
            bounds = tab.get_geometry()
            self.assertEqual((bounds.x, bounds.y, bounds.width, bounds.height), (1277, -5, 500, 700))
            self.assertEqual(client.get_input_focus().focus, other)
            self.assertEqual(property_snapshot(root, active), [other.id])

    def test_native_request_is_observed_without_a_move(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            desktop = StaticDesktop(x)
            client = display.Display()
            stack.callback(client.close)
            root = client.screen().root
            atom = client.intern_atom
            self.assertFalse(root.get_attributes().all_event_masks & X.SubstructureRedirectMask)
            windows = []
            for i in range(3):
                w = root.create_window(0, 0, 100, 100, 0, X.CopyFromParent)
                w.change_property(atom("_NET_WM_PID"), Xatom.CARDINAL, 32, [os.getpid()])
                w.change_property(atom("_NET_WM_WINDOW_TYPE"), Xatom.ATOM, 32,
                                  [atom("_NET_WM_WINDOW_TYPE_NORMAL")])
                w.map()
                windows.append(w)
            client.sync()
            a, b, tab = desktop.clients()
            desktop.place([a, b, tab], tab)
            self.assertEqual(client.get_input_focus().focus, windows[2])
            self.assertEqual([(w.get_geometry().x, w.get_geometry().width,
                               w.get_geometry().height) for w in windows],
                             [(0, 640, 1080), (640, 640, 1080), (1280, 640, 1080)])
            # Simulate a client's configure reaching X after the initial placement.
            windows[2].configure(x=419, y=597)
            windows[0].set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
            client.sync()

            def frame(w):
                bounds = w.get_geometry()
                return bounds.x, bounds.y, bounds.width, bounds.height

            desktop.settle([a, b, tab], tab, frame, lambda w: x.get_input_focus().focus == w)
            self.assertEqual(frame(windows[2]), (1280, 0, 640, 1080))
            self.assertEqual(client.get_input_focus().focus, windows[2])
            x.screen().root.change_attributes(event_mask=X.SubstructureNotifyMask)
            x.sync()

            def request(w, direction, px=1422, button=0):
                root.send_event(event.ClientMessage(window=w, client_type=atom("_NET_WM_MOVERESIZE"),
                                                    data=(32, [px, 21, direction, button, 0])),
                                event_mask=X.SubstructureNotifyMask | X.SubstructureRedirectMask)
                client.sync()

            request(windows[2], 8)
            self.assertEqual(desktop.outcome(tab, 1430, 21), "move")
            self.assertEqual(windows[2].get_geometry().x, 1280)
            request(windows[2], 8, px=1430, button=1)
            self.assertEqual(desktop.outcome(tab, 1430, 21), "move")
            for px, button in ((1405, 0), (1422, 2)):
                request(windows[2], 8, px=px, button=button)
                with self.assertRaises(RuntimeError):
                    desktop.outcome(tab, 1430, 21)
            request(windows[1], 8)
            with self.assertRaises(RuntimeError):
                desktop.outcome(tab, 1430, 21)
            request(windows[2], 11)
            with self.assertRaises(RuntimeError):
                desktop.outcome(tab, 1430, 21)
            windows[2].destroy()
            client.sync()
            self.assertEqual(desktop.outcome(tab, 1430, 21), "destroy")
            windows[0].change_property(atom("_GTK_FRAME_EXTENTS"), Xatom.CARDINAL, 32,
                                       [3, 4, 5, 6])
            client.sync()
            desktop.place([a, b], a)
            self.assertEqual(frame(windows[0]), (-3, -5, 967, 1091))
            self.assertEqual(windows[1].get_geometry().x, 960)
            self.assertEqual(client.get_input_focus().focus, windows[0])
            request(windows[1], 8)
            windows[1].destroy()
            client.sync()
            with self.assertRaisesRegex(RuntimeError, "ambiguous"):
                desktop.outcome(b, 1430, 21)


class SelectionClick(unittest.TestCase):
    def test_one_click_cleanup_and_bounded_transitions(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            client = display.Display()
            stack.callback(client.close)
            root = client.screen().root
            a, b = [root.create_window(i * 960, 0, 960, 1080, 0, X.CopyFromParent,
                                       event_mask=X.ButtonPressMask | X.ButtonReleaseMask)
                    for i in range(2)]
            for w in (a, b):
                w.map()
            client.sync()
            first, new = b"PRIVATE-A", b"merge-123456-2-3-4 PRIVATE"
            target, other = [x.create_resource_object("window", w.id) for w in (a, b)]
            active = client.intern_atom("_NET_ACTIVE_WINDOW")
            root.change_property(active, Xatom.WINDOW, 32, [a.id])
            name = client.intern_atom("_NET_WM_NAME")
            utf8 = client.intern_atom("UTF8_STRING")
            xtest.fake_input(x, X.MotionNotify, x=395, y=21)
            x.sync()

            def check_click(output=None):
                client.sync()
                events = [client.next_event() for _ in range(client.pending_events())]
                self.assertEqual([(e.type, e.window, e.detail) for e in events],
                                 [(X.ButtonPress, a, 1), (X.ButtonRelease, a, 1)])
                self.assertGreaterEqual((events[1].time - events[0].time) % 2**32, 40)
                self.assertEqual(root.query_pointer().mask, 0)
                if output is None:
                    return None
                self.assertNotIn("PRIVATE", output.getvalue())
                self.assertNotIn("123456", output.getvalue())
                self.assertNotIn("9-9-9-9", output.getvalue())
                return json.loads(output.getvalue().split("selection click ")[1])

            # The child at press differs from the candidate. Release must still arrive.
            output = io.StringIO()
            with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "held"):
                browser.selection_click(x, other, 395, 21, first, new, self.fail)
            self.assertFalse(check_click(output)["child_match"])

            closed = io.StringIO()
            closed.close()
            with redirect_stdout(closed), self.assertRaisesRegex(RuntimeError, "held"):
                browser.selection_click(x, other, 395, 21, first, new, self.fail)
            check_click()

            # Force a real deferred QueryPointer error. The independent client
            # must already see release without another round trip on x.
            gone = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
            gone.destroy()
            client.sync()
            with self.assertRaises(error.BadWindow):
                browser.selection_press(x, x.create_resource_object("window", gone.id))
            check_click()

            samples = 0

            def snapshot():
                return (b.get_geometry().x == 960, client.get_input_focus().focus == a,
                        property_snapshot(root, active) == [a.id], bytes(property_snapshot(a, name)))

            def sample():
                nonlocal samples
                samples += 1
                # A transient exact title, then the same nonce with a changed suffix.
                value = new if samples < 5 else (first if samples % 2 else new + b"-suffix")
                if samples == 7:
                    value = b"merge-9-9-9-9 PRIVATE"
                a.change_property(name, utf8, 8, value)
                (b if samples == 3 else a).set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
                return snapshot()

            output = io.StringIO()
            with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "timeout: click"):
                browser.selection_click(x, target, 395, 21, first, new, sample, timeout=1)
            trace = check_click(output)
            self.assertTrue(trace["held"] and trace["child_match"])
            states = trace["states"]
            self.assertEqual(len(states), 8)
            self.assertGreater(trace["omitted"], 0)
            self.assertEqual(len(states) + trace["omitted"], samples - 1)
            self.assertEqual(states[-1]["first"], samples % 2 == 1)
            self.assertEqual(states[-1]["nonce_match"], samples % 2 == 0)
            self.assertTrue(states[0]["new"] and states[0]["pair"])
            self.assertFalse(states[1]["input"])
            self.assertTrue(states[1]["active"])
            self.assertTrue(states[3]["first"] and not states[3]["nonce_present"])
            self.assertTrue(states[4]["nonce_match"] and not states[4]["new"])
            self.assertTrue(states[5]["nonce_present"] and not states[5]["nonce_match"])
            offsets = [trace["held_ms"], trace["released_ms"], *(s["ms"] for s in states),
                       trace["end_ms"]]
            self.assertEqual(offsets, sorted(offsets))

            # A single geometry disturbance restarts the four-sample streak.
            samples = 0
            a.change_property(name, utf8, 8, new)

            def converging():
                nonlocal samples
                samples += 1
                b.configure(x=961 if samples == 2 else 960)
                return snapshot()

            output = io.StringIO()
            with redirect_stdout(output):
                browser.selection_click(x, target, 395, 21, first, new, converging)
            self.assertEqual(samples, 6)
            self.assertEqual([s["pair"] for s in check_click(output)["states"]], [True, False, True])


class ManagedCaption(unittest.TestCase):
    def test_caption_cannot_replace_a_merge(self):
        for mode in ("single", "multi", "direct", "early-held", "late-press", "direct-short"):
            with self.subTest(mode=mode):
                run = subprocess.run([sys.executable, "-B", browser.__file__, "chromium",
                                      "/nonexistent", "/nonexistent", "--caption-swap",
                                      "--merge-source", mode], capture_output=True, timeout=3)
                self.assertEqual(run.returncode, 2)
                self.assertIn(b"not allowed with argument --caption-swap", run.stderr)
        run = subprocess.run([sys.executable, "-B", browser.__file__, "firefox",
                              "/nonexistent", "/nonexistent", "--caption-swap"],
                             capture_output=True, timeout=3)
        self.assertEqual(run.returncode, 2)
        self.assertIn(b"caption swap requires Chromium", run.stderr)

    def test_request_and_live_motion_are_both_required(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            client = display.Display()
            stack.callback(client.close)
            root = client.screen().root
            windows = [root.create_window(i * 640, 0, 640, 1080, 0, X.CopyFromParent)
                       for i in range(3)]
            for w in windows:
                w.map()
            client.sync()
            a, b, source = [x.create_resource_object("window", w.id) for w in windows]
            root_mask = X.SubstructureNotifyMask
            x.screen().root.change_attributes(event_mask=root_mask)
            move = x.intern_atom("_NET_WM_MOVERESIZE")
            title = x.intern_atom("_NET_WM_NAME")
            b.change_attributes(event_mask=X.PropertyChangeMask | X.FocusChangeMask)
            x.sync()

            def observe():
                client.sync()
                x.sync()
                return [x.next_event() for _ in range(x.pending_events())]

            def request(window=windows[2], data=(1702, 21, 8, 0, 0), fmt=32):
                root.send_event(event.ClientMessage(window=window, client_type=move,
                                                    data=(fmt, data)), event_mask=root_mask)
                return observe()

            windows[2].configure(y=-16)
            observe()
            valid = request()
            windows[2].configure(x=1276, y=-8)
            inset_motion = observe()
            windows[2].configure(x=1264, y=139)
            motion = observe()
            windows[0].configure(x=1280)
            windows[2].configure(x=0, y=0)
            swap = observe()

            def verify(before, after):
                browser.verify_caption_trace(before + after, len(before), move, (a, b, source),
                                             (1710, 21), (640, 0, 640, 1080), {title}, source_y=-16)

            verify(valid + motion, swap)
            verify(valid + inset_motion, swap)
            root.send_event(event.ConfigureNotify(event=root, window=windows[2], above_sibling=X.NONE,
                                                   x=1264, y=139, width=640, height=1080,
                                                   border_width=0, override=0), event_mask=root_mask)
            synthetic = observe()
            self.assertTrue(synthetic[0].send_event)
            windows[1].set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
            focus = observe()
            self.assertTrue(any(e.type == X.FocusIn for e in focus))
            windows[1].configure(x=641)
            windows[1].configure(x=640)
            drift = observe()
            windows[1].change_property(title, Xatom.STRING, 8, b"changed")
            changed = observe()
            windows[2].unmap()
            windows[2].map()
            remap = observe()
            for label, before, after in (
                    ("no request", motion, swap), ("snap only", valid, swap),
                    ("movement too late", valid, motion + swap),
                    ("movement before request", motion + valid, swap),
                    ("synthetic motion", valid + synthetic, swap),
                    ("held duplicate", valid + valid + motion, swap),
                    ("resize", request(data=(1702, 21, 4, 0, 0)) + motion, swap),
                    ("held cancel", valid + request(data=(1702, 21, 11, 0, 0)) + motion, swap),
                    ("wrong XID", request(windows[0]) + motion, swap),
                    ("off step", request(data=(1703, 21, 8, 0, 0)) + motion, swap),
                    ("wrong y", request(data=(1702, 22, 8, 0, 0)) + motion, swap),
                    ("pager", request(data=(1702, 21, 8, 0, 2)) + motion, swap),
                    ("wrong coordinates", request(data=(1422, 21, 8, 0, 0)) + motion, swap),
                    ("wrong button", request(data=(1702, 21, 8, 2, 0)) + motion, swap),
                    ("wrong origin", request(data=(1702, 21, 8, 0, 99)) + motion, swap),
                    ("wrong format", request(data=[0] * 10, fmt=16) + motion, swap),
                    ("cancel", valid + motion, request(data=(0, 0, 11, 0, 0)) + swap),
                    ("duplicate", valid + motion, valid + swap),
                    ("source remap", valid + motion, remap + swap),
                    ("control title", valid + motion, changed + swap),
                    ("control focus", valid + motion + focus, swap),
                    ("control drift", valid + motion + drift, swap)):
                with self.subTest(label=label), self.assertRaises(RuntimeError):
                    verify(before, after)


class MergeTiming(unittest.TestCase):
    def test_short_animation_only_changes_chromium_source(self):
        scale = "--animation-duration-scale=0.25"
        for profile in (Path("blank-A"), Path("blank-B"), Path("cold")):
            direct = browser.chromium_flags(profile, "direct")
            self.assertFalse(any("animation-duration" in arg for arg in direct))
            for mode in browser.MERGE_DELAYS:
                expected = [scale] if (mode, profile.name) == ("direct-short", "blank-A") else []
                self.assertEqual(browser.chromium_flags(profile, mode), direct + expected)

    def test_controls_deliver_same_held_path(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            root = x.screen().root
            root.change_attributes(event_mask=X.ButtonPressMask | X.Button1MotionMask |
                                   X.ButtonReleaseMask)
            for mode in ("early-held", "late-press"):
                with self.subTest(mode=mode):
                    xtest.fake_input(x, X.MotionNotify, x=1430, y=21)
                    for request in browser.merge_start(mode, 1430, 21):
                        xtest.fake_input(x, **request)
                    xtest.fake_input(x, X.ButtonRelease, 1)
                    x.sync()
                    events = [x.next_event() for _ in range(x.pending_events())]
                    self.assertEqual([(e.type, e.root_x, e.root_y, e.state) for e in events], [
                        (X.ButtonPress, 1430, 21, 0),
                        *((X.MotionNotify, x_pos, 21, X.Button1Mask)
                          for x_pos in range(1426, 1405, -4)),
                        (X.ButtonRelease, 1406, 21, X.Button1Mask),
                    ])
                    if mode == "early-held":
                        # X timestamps wrap at 32 bits. Allow timer granularity;
                        # the exact requested delay is checked separately below.
                        hold = (events[1].time - events[0].time) & 0xffffffff
                        self.assertGreaterEqual(hold, 200)

    def test_matched_motion_after_different_presses(self):
        # Check the XTEST requests, not elapsed time on a loaded runner.
        for mode, press_ms, first_motion_ms in (
                ("direct", 80, 96), ("direct-short", 80, 96), ("single", 80, 96), ("multi", 80, 96),
                ("early-held", 80, 320), ("late-press", 320, 320)):
            with self.subTest(mode=mode):
                press, *motions = browser.merge_start(mode, 1430, 21)
                self.assertEqual(press, dict(event_type=X.ButtonPress, detail=1, time=press_ms))
                self.assertEqual(len(motions), 6)
                elapsed = press["time"]
                for i, motion in enumerate(motions):
                    elapsed += motion["time"]
                    self.assertEqual(elapsed, first_motion_ms + i * 16)
                    self.assertEqual(motion, dict(event_type=X.MotionNotify, x=1426 - i * 4,
                                                  y=21, time=first_motion_ms - press_ms if i == 0 else 16))


class StartupReadiness(unittest.TestCase):
    def test_partial_line_deadline(self):
        # Keep stdout open even after a second fragment. The child's alarm
        # bounds the regression if ready() blocks waiting for a newline.
        writer = """
import os, signal
os.write(1, b'unix:')
signal.signal(signal.SIGALRM, lambda *_: os.write(1, b'path='))
signal.alarm(3)
signal.pause()
signal.signal(signal.SIGALRM, signal.SIG_DFL)
signal.alarm(6)
signal.pause()
"""
        with ExitStack() as stack:
            child = browser.start(stack, sys.executable, "-I", "-c", writer,
                                  stdout=subprocess.PIPE, env={})
            started = time.monotonic()
            with self.assertRaisesRegex(RuntimeError, "server startup timeout"):
                browser.ready(child)
            elapsed = time.monotonic() - started
            self.assertGreaterEqual(elapsed, 5)
            self.assertLess(elapsed, 7)
            self.assertIsNone(child.poll())
        self.assertEqual(child.returncode, -signal.SIGTERM)
        self.assertTrue(child.stdout.closed)

    def test_line_limits(self):
        for data, failure in (("", "failed"), ("42", "failed"), (" \n", "failed"),
                              ("x" * 4097, "too long"), ("x" * 4097 + "\n", "too long"),
                              ("x" * 4096 + "\n", None)):
            with self.subTest(length=len(data), newline=data.endswith("\n")):
                with ExitStack() as stack:
                    child = browser.start(stack, sys.executable, "-I", "-c",
                                          "import sys; sys.stdout.write(sys.argv[1])", data,
                                          stdout=subprocess.PIPE, env={})
                    if failure:
                        with self.assertRaisesRegex(RuntimeError, "server startup " + failure):
                            browser.ready(child)
                    else:
                        self.assertEqual(browser.ready(child), data[:-1])
                self.assertIsNotNone(child.returncode)
                self.assertTrue(child.stdout.closed)


class RendererSandbox(unittest.TestCase):
    def test_process_type_boundaries(self):
        exe = b"/usr/lib/chromium/chromium"
        self.assertEqual(browser.renderer_form(exe + b"\0--type=renderer\0--lang=en\0"), "argv")
        self.assertEqual(browser.renderer_form(b"/proc/self/exe --type=renderer\0\0"), "title")
        for suffix in (b" --type=renderer-helper", b" --type=utility --type=renderer",
                       b" --type=renderer\0--lang=en", b"\0--label= --type=renderer\0",
                       b"\t--type=renderer", b" --type=renderer\t--lang=en"):
            self.assertIsNone(browser.renderer_form(exe + suffix))
        self.assertIsNone(browser.renderer_form(b"other --type=renderer"))

    def test_flattened_renderer_still_requires_isolation(self):
        # Present a single argv[0] like Chromium's setproctitle, using a real
        # unsandboxed descendant. It must reach, and fail, the kernel checks.
        self.check_renderer_failure("/usr/lib/chromium/chromium --type=renderer --lang=en-US",
                                    "lacks sandbox evidence", 1)

    def test_unknown_renderer_title_cannot_be_skipped(self):
        self.check_renderer_failure("/opt/chromium --type=renderer --lang=en-US",
                                    "unrecognized renderer", 0)

    def check_renderer_failure(self, title, message, recognized):
        parent = """
import subprocess, sys
with subprocess.Popen([sys.argv[1]], executable="/bin/cat", stdin=subprocess.PIPE):
    print("ready", flush=True)
    sys.stdin.buffer.read(1)
"""
        with subprocess.Popen([sys.executable, "-I", "-c", parent, title],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
            try:
                self.assertEqual(browser.ready(child), "ready")
                counts = {}
                with self.assertRaisesRegex(RuntimeError, message):
                    browser.wait("renderer detection", lambda: browser.renderer_sandbox(child, counts),
                                 timeout=1)
                self.assertEqual((counts["markers"], counts["title"], counts["verified"]),
                                 (1, recognized, 0))
            finally:
                child.stdin.close()
                child.wait(timeout=3)


class BrowserIsolation(unittest.TestCase):
    def test_teardown(self):
        for failure in (None, "Xvfb", "probe", "dbus-daemon"):
            with self.subTest(failure=failure):
                self.check_teardown(failure)

    def check_teardown(self, failure):
        # Retain real objects so implicit finalization cannot mask a leak.
        sockets = []
        peers = []
        children = []
        start = browser.start

        class TrackedSocket(socket.socket):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, **kwargs)
                sockets.append(self)

            def connect(self, address):
                super().connect(address)
                peers.append(self.getpeername())
                if failure == "probe" and len(peers) == 2:
                    # EOF is not proof that the X server rejected credentials.
                    self.shutdown(socket.SHUT_RD)

        def launch(stack, command, *args, **kwargs):
            if command == failure:
                # A real EOF before the display number or bus address.
                command, args = "/bin/false", ()
            child = start(stack, command, *args, **kwargs)
            children.append(child)
            return child

        with tempfile.TemporaryDirectory() as directory, ExitStack() as scope:
            scope.callback(os.chdir, Path.cwd())
            scope.callback(os.environ.update, os.environ.copy())
            scope.callback(os.environ.clear)
            scope.enter_context(patch.object(socket, "socket", TrackedSocket))
            scope.enter_context(patch.object(browser, "start", launch))
            if failure == "probe":
                scope.enter_context(self.assertRaisesRegex(RuntimeError, "incomplete Xvfb setup"))
            elif failure:
                scope.enter_context(self.assertRaisesRegex(RuntimeError, "server startup failed"))
            with ExitStack() as resources:
                x = isolate(resources, Path(directory))
                x.sync()
                self.assertTrue(os.environ["DBUS_SESSION_BUS_ADDRESS"].startswith("unix:"))
                self.assertTrue(all(child.poll() is None for child in children))

        self.assertEqual(len(children), 1 if failure in ("Xvfb", "probe") else 2)
        if failure != "Xvfb":
            self.assertEqual(len(peers), 2)
            self.assertEqual(peers[0], peers[1])
        with self.subTest(resource="sockets"):
            self.assertEqual([sock.fileno() for sock in sockets], [-1] * len(sockets))
        for child in children:
            self.assertIsNotNone(child.returncode)
            with self.subTest(resource=child.args[0]):
                self.assertTrue(child.stdout.closed)


class RemapDiagnostics(unittest.TestCase):
    def test_trailing_evidence_only(self):
        prefix = ("x11_window: 0x00000012\napp_name: PRIVATE\ntitle: λ\n"
                  "size_hints: None\nx11_worker: hide_gen=999 hide_result=none verified_show=None\n"
                  "x11_plan: None pending_hide=None retry=None\nsize_hints: None\n")
        worker = "x11_worker: hide_gen=1 hide_result=none verified_show=None"
        plan = "x11_plan: Some(4) pending_hide=Some((4, true)) retry=Some(TimeoutScheduled(SimInstant(9)))"
        error_row = "x11_last_wal_error: plan=4 seq=3 failure=Deadline"
        timing = ('x11_wal_us: plan=4 seq=3 in_first32=true queue=Some(80) '
                  'locked=Some(95) rename=Some(126) renamed=Some((60500, true)) '
                  'returned=Some((60510, "ok")) wait=Some(11) '
                  'verdict=Some((51000, "deadline")) hide_dispatch=None')

        def trace(rows, xid=18):
            return browser.trace_rows((prefix + "\n".join(rows) + "\n").encode(), xid)

        for state in ("none", "unverified", "already-hidden", "property-failed",
                      "unmap-failed", "unmapped", "minimized"):
            row = worker.replace("=none", "=" + state)
            self.assertEqual(trace([row, "geometry_fsm: PRIVATE", plan]), [row, plan])
        for state in ("locked", "grace"):
            self.assertEqual(trace([worker, f"x11_session: {state}", plan]), [worker, plan])
        self.assertEqual(trace([worker, "x11_session: PRIVATE", plan]), [])
        for sample in ("x11_wal_us: busy", timing, timing.replace(" queue=", " reused=true queue="),
                       timing + " sched=incomplete",
                       timing + " sched=complete pre_ns=1 post_ns=2 bracket_ns=3 "
                       "schedstat=unavailable switches=unavailable",
                       timing + " sched=complete pre_ns=1 post_ns=2 bracket_ns=3 "
                       "cpu_ns=1 rq_ns=2 slices=3 voluntary=0 involuntary=0"):
            rows = [worker, sample, plan, error_row]
            self.assertEqual(trace(rows), rows)
        rows = [worker] + [timing] * 6 + [plan]
        self.assertEqual(trace(rows), rows)
        self.assertEqual(trace(rows, 19), [])
        for invalid in ([worker, timing + " sched=complete", plan], rows + ["PRIVATE"],
                        [worker, *rows[1:], "x11_last_wal_error: plan=4 seq=3 failure=PRIVATE"],
                        [worker, timing, *rows[1:]], [worker, "x11_wal_us: busy", timing, plan],
                        [worker.replace("none", "PRIVATE"), plan], [worker, plan + " PRIVATE"]):
            self.assertEqual(trace(invalid), [])

    def test_cli_limits(self):
        for code, failure in (("import os; os.write(1, b'x'*65537)", ValueError),
                              ("import signal; signal.pause()", TimeoutError),
                              ("import os, signal; os.close(1); signal.pause()", subprocess.TimeoutExpired)):
            with self.subTest(code=code), self.assertRaises(failure):
                browser.cli_output(sys.executable, "/unused", time.monotonic() + 0.5, "-c", code)

    def test_missing_move_and_switch_before_cleanup(self):
        default = Path(__file__).resolve().parents[3] / "target/debug"
        binaries = Path(os.environ.get("AEROGRID_REMAP_BIN_DIR", default)).absolute()
        expect_timings = os.environ.get("AEROGRID_REMAP_REQUIRE_TIMINGS") == "1"
        binary = binaries / "aerogrid-daemon"
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            home = Path(directory)
            x = isolate(stack, home)
            root = x.screen().root
            atom = x.intern_atom
            cfg = home / "test.toml"
            cfg.write_text("config-version = 2\n[mode.main.binding]\n"
                           "alt-shift-2 = 'move-node-to-workspace 2'\n"
                           "alt-2 = 'workspace 2'\nalt-1 = 'workspace 1'\n")
            wal = home / "state/recovery.json"
            daemon = browser.start(stack, binary, "--backend", "x11", "--display",
                                   os.environ["DISPLAY"], "--config-path", cfg, "--socket",
                                   home / "run/s.sock", "--wal-path", wal,
                                   env=dict(os.environ, AEROGRID_X11_WAL_TIMINGS="1"))
            active = atom("_NET_ACTIVE_WINDOW")
            lifetime = atom("_AEROGRID_WINDOW_LIFETIME")
            browser.wait("WM", lambda: property_snapshot(root, atom("_NET_SUPPORTING_WM_CHECK")))
            targets = {}
            for label in ("A", "B"):
                w = root.create_window(0, 0, 400, 300, 0, X.CopyFromParent)
                w.set_wm_class("fixture", "Fixture")
                w.change_property(atom("_NET_WM_NAME"), atom("UTF8_STRING"), 8, b"PRIVATE-TITLE")
                w.change_property(atom("_NET_WM_PID"), atom("CARDINAL"), 32, [os.getpid()])
                w.map()
                browser.wait(label, lambda: property_snapshot(root, active) == [w.id])
                targets[label] = (w.id, os.getpid(), property_snapshot(w, lifetime))

            def failure(path, probe=None, stage="remap B"):
                def broken():
                    raise RuntimeError("original")

                output = io.StringIO()
                expected = f"^timeout: {stage}$" if probe else "^original$"
                with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, expected):
                    browser.wait_for_workspace(stage, probe or broken, path, daemon, targets, timeout=0.1)
                line = output.getvalue()
                self.assertEqual(len(line.splitlines()), 1)
                self.assertNotIn("PRIVATE", line)
                self.assertNotIn(directory, line)
                for _, _, marker in targets.values():
                    self.assertNotIn(json.dumps(marker, separators=(",", ":")), line.replace(" ", ""))
                prefix = f"{stage} snapshot daemon alive True "
                self.assertTrue(line.startswith(prefix), line)
                return line.removeprefix(prefix).strip()

            # Withhold Alt+Shift+2: B stays focused in the original split.
            report = json.loads(failure(wal, lambda: w.get_attributes().map_state == X.IsUnmapped,
                                        "move B"))
            self.assertEqual(report["input"], "B")
            self.assertTrue(report["B"]["active"])
            for label in targets:
                self.assertEqual(report[label]["mapped"], X.IsViewable)
                self.assertTrue(report[label]["lifetime"])
                self.assertEqual(report[label]["frame"][2:], [960, 1080])
            self.assertEqual(report["wal"], "absent")

            def key(*names):
                keys = [x.keysym_to_keycode(XK.string_to_keysym(k)) for k in names]
                for code in keys:
                    xtest.fake_input(x, X.KeyPress, code)
                for code in reversed(keys):
                    xtest.fake_input(x, X.KeyRelease, code)
                x.sync()

            key("Alt_L", "Shift_L", "2")
            browser.wait("B parked", lambda: w.get_attributes().map_state == X.IsUnmapped
                         and property_snapshot(root, active) == [targets["A"][0]])

            # Withhold Alt+2: B cannot become viewable.
            report = json.loads(failure(wal, lambda: w.get_attributes().map_state == X.IsViewable))
            self.assertEqual(report["input"], "A")
            self.assertTrue(report["A"]["active"])
            self.assertEqual(report["A"]["frame"], [0, 0, 1920, 1080])
            self.assertEqual(report["B"]["mapped"], X.IsUnmapped)
            self.assertTrue(report["B"]["hidden"] and report["B"]["lifetime"])
            self.assertTrue(report["wal"]["B"]["identity"])
            self.assertFalse(report["wal"]["A"]["identity"])

            key("Alt_L", "2")
            a = x.create_resource_object("window", targets["A"][0])

            def a_parked():
                if (a.get_attributes().map_state != X.IsUnmapped
                        or property_snapshot(root, active) != [w.id]):
                    return False
                # B's show confirmation can prune its entry after A is unmapped.
                try:
                    entries = json.loads(wal.read_text())["entries"]
                except FileNotFoundError:
                    return False
                return [entry["handle"] for entry in entries] == [a.id]

            browser.wait("A parked", a_parked)

            # Withhold Alt+1: A remains parked while B owns input.
            report = json.loads(failure(wal, lambda: a.get_attributes().map_state == X.IsViewable,
                                        "remap A"))
            self.assertEqual(report["input"], "B")
            self.assertTrue(report["B"]["active"])
            self.assertEqual(report["B"]["frame"], [0, 0, 1920, 1080])
            self.assertEqual(report["A"]["mapped"], X.IsUnmapped)
            self.assertTrue(report["A"]["hidden"] and report["A"]["lifetime"])
            self.assertTrue(report["wal"]["A"]["identity"])
            self.assertFalse(report["wal"]["B"]["identity"])

            output = io.StringIO()
            diagnostic = (binaries / "aerogrid", home / "run/s.sock")
            with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "^timeout: remap A$"):
                browser.wait_for_workspace("remap A", lambda: a.get_attributes().map_state == X.IsViewable,
                                           wal, daemon, targets, diagnostic=diagnostic, timeout=0.1)
            lines = output.getvalue().splitlines()
            self.assertTrue(lines[0].startswith("remap A snapshot daemon alive True "))
            self.assertNotIn("PRIVATE", output.getvalue())
            self.assertNotIn(directory, output.getvalue())
            self.assertTrue(lines[1].startswith("remap A trace B x11_worker: "))
            for label in "BA":
                prefix = f"remap A trace {label} "
                rows = [line.removeprefix(prefix) for line in lines if line.startswith(prefix)]
                self.assertTrue(rows[0].startswith("x11_worker: "))
                self.assertTrue(any(row.startswith("x11_plan: ") for row in rows))
                if expect_timings:
                    self.assertTrue(any(row.startswith("x11_wal_us: plan=") and
                                        "in_first32=true" in row and '"ack"' in row for row in rows))

            def broken():
                raise RuntimeError("original")

            output = io.StringIO()
            with redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "^original$"):
                browser.wait_for_workspace("move B", broken, wal, daemon, targets,
                                           diagnostic=(home / "PRIVATE", diagnostic[1]))
            self.assertEqual(output.getvalue().splitlines()[1:], ["move B trace unavailable"])

            key("Alt_L", "1")
            browser.wait("A restored", lambda: a.get_attributes().map_state == X.IsViewable
                         and property_snapshot(root, active) == [a.id])
            bad = home / "PRIVATE"
            bad.write_bytes(b"x" * 65537)
            self.assertEqual(json.loads(failure(bad))["wal"], "oversized")
            bad.write_text("PRIVATE-WAL")
            w.destroy()
            x.sync()
            report = json.loads(failure(bad))
            self.assertEqual(report["B"]["window"], "vanished")
            self.assertEqual(report["wal"], "invalid")
            x.grab_server()
            x.sync()
            try:
                self.assertEqual(failure(wal), "timeout")
            finally:
                x.ungrab_server()
                x.sync()


class BrowserProperties(unittest.TestCase):
    def test_snapshot(self):
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            stack.callback(os.chdir, Path.cwd())
            stack.callback(os.environ.update, os.environ.copy())
            stack.callback(os.environ.clear)
            x = isolate(stack, Path(directory))
            window = x.screen().root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
            name = x.intern_atom("_NET_WM_NAME")
            utf8 = x.intern_atom("UTF8_STRING")
            self.assertEqual(property_snapshot(window, name), [])
            original = b"x" * 96
            window.change_property(name, utf8, 8, original)
            get = window.get_property
            offsets = []

            def shrink(prop, kind, offset, length, *args, **kwargs):
                offsets.append(offset)
                reply = get(prop, kind, offset, length, *args, **kwargs)
                if len(offsets) == 1:
                    # A second request at python-xlib's default offset of
                    # ten words would now start beyond the new end.
                    window.change_property(name, utf8, 8, b"short")
                    x.sync()
                return reply

            window.get_property = shrink
            self.assertEqual(bytes(property_snapshot(window, name)), original)
            self.assertEqual(offsets, [0])
            self.assertEqual(bytes(property_snapshot(window, name)), b"short")
            self.assertEqual(offsets, [0, 0])

            limit = b"x" * 65536
            window.change_property(name, utf8, 8, limit)
            self.assertEqual(bytes(property_snapshot(window, name)), limit)
            window.change_property(name, utf8, 8, limit + b"x")
            with self.assertRaisesRegex(RuntimeError, "bytes_after=1$"):
                property_snapshot(window, name)
            self.assertEqual(offsets, [0] * 4)
            lifetime = x.intern_atom("_AEROGRID_WINDOW_LIFETIME")
            words = [0, 1, 0x80000000, 0xffffffff]
            window.change_property(lifetime, x.intern_atom("CARDINAL"), 32, words)
            self.assertEqual(property_snapshot(window, lifetime), words)
            window.destroy()
            with self.assertRaises(error.BadWindow):
                property_snapshot(window, name)


if __name__ == "__main__":
    unittest.main()
