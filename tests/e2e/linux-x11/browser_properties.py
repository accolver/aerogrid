"""#111: change an actual Xvfb property immediately after the first reply."""

from contextlib import ExitStack
import os
from pathlib import Path
import tempfile
import unittest

from Xlib import X, error

from browser import isolate, property_snapshot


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
