"""Private Xvfb isolation and property snapshot regressions (#111, #114)."""

from contextlib import ExitStack
import os
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import patch

from Xlib import X, error

import browser
from browser import isolate, property_snapshot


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
