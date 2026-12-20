"""Identity checks for the replacement daemon's private Plasma recovery journal."""

import unittest

from kwin_shortcut import replacement_wal


class ReplacementWal(unittest.TestCase):
    def test_exact_fixture_identity(self):
        first = dict(handle=10, pid=37, hide_method="WaylandMinimize")
        second = dict(first, handle=11)

        def matches(*entries, daemon=73):
            return replacement_wal(dict(daemon_pid=daemon, entries=list(entries)), 73, 37, {10, 11})

        self.assertTrue(matches(second, first))
        self.assertFalse(matches(first, second, daemon=72))
        self.assertFalse(matches(first, second, first))
        self.assertFalse(matches(first))
        for stale in (first, dict(second, handle=12), dict(second, pid=38),
                      dict(second, handle=11.0), dict(second, hide_method="CornerPark")):
            with self.subTest(stale=stale):
                self.assertFalse(matches(first, stale))
