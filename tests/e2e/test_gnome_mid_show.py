"""Offline checks for the native GNOME mid-show failure record."""

import json
from pathlib import Path
import tempfile
import unittest

from desktop import save_gnome_failure


class MidShowEvidence(unittest.TestCase):
    def test_replacement_requires_fresh_wal_for_same_lifetime_and_frame(self):
        from gnome_replacement import check_journal
        entry = dict(handle=17, pid=91, process_start_time=0,
                     restore_rect=dict(x=8, y=40, width=628, height=752))
        old = dict(schema_version=1, daemon_pid=42, wal_seq=2, updated_at_ms=20,
                   entries=[entry], blake3_hex="a" * 64)
        new = dict(old, wal_seq=4, updated_at_ms=21, blake3_hex="b" * 64)
        check_journal(old, new)
        for bad in (old, dict(new, wal_seq=3), dict(new, daemon_pid=43),
                    dict(new, updated_at_ms=19), dict(new, blake3_hex="a" * 64),
                    dict(new, blake3_hex="invalid"), dict(new, entries=[dict(entry, process_start_time=124)]),
                    dict(new, entries=[dict(entry, restore_rect=dict(entry["restore_rect"], x=0))])):
            with self.assertRaises(RuntimeError):
                check_journal(old, bad)

    def test_prune_must_be_newer_and_remove_only_the_parked_entry(self):
        from gnome_prune import check_candidate
        old = dict(schema_version=1, daemon_pid=42, os_boot_id="boot", monitors=[1],
                   wal_seq=7, updated_at_ms=91, entries=[{"handle": 17}], blake3_hex="a" * 64)
        new = dict(old, wal_seq=9, updated_at_ms=92, entries=[], blake3_hex="b" * 64)
        check_candidate(old, new)
        for key, bad in dict(daemon_pid=43, monitors=[], os_boot_id="other", wal_seq=7,
                             updated_at_ms=90, entries=old["entries"], blake3_hex="a" * 64).items():
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                check_candidate(old, dict(new, **{key: bad}))

    def test_last_observation_survives_later_frames_and_failed_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            cut = dict(id=17, hide=10, show=11, connected=False, disconnected=True,
                       armed=False, armedUs=200, firedUs=3000200, timerRestored=1,
                       timerFailed=0, owned=[], firstStream=1, stream=2, withheld=1)
            window = dict(pid=91, id=17, title="private", frame=[8, 40, 628, 752],
                          minimized=False, focused=True, changes=2, flags=[False] * 5)
            last = dict(seq=45, windows=[window, dict(window, id=18, pid=92)],
                        midShow=dict(cut, unrelated="private"))
            (work / "frames.json").write_text(json.dumps(dict(seq=46, windows=[])))
            save_gnome_failure(work, "/bin/false", 91, 42, {}, last_mid_show=last)
            raw = (work / "failure.json").read_text()
            self.assertNotIn("private", raw)
            saved = json.loads(raw)
            self.assertEqual(saved["native"]["seq"], 46)
            sample = saved["last_mid_show"]
            self.assertEqual(sample["seq"], 45)
            self.assertEqual(sample["midShow"], cut)
            self.assertEqual(sample["windows"][0]["flags"], window["flags"])
            self.assertEqual([(w["id"], w["changes"]) for w in sample["windows"]], [(17, 2)])


if __name__ == "__main__":
    unittest.main()
