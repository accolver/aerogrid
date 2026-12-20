"""Offline checks for the native GNOME mid-show failure record."""

import json
from pathlib import Path
import tempfile
import unittest

from desktop import save_gnome_failure


class MidShowEvidence(unittest.TestCase):
    def test_last_observation_survives_later_frames_and_failed_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            cut = dict(id=17, hide=10, show=11, connected=False, disconnected=True,
                       armed=False, armedUs=200, firedUs=3000200, timerRestored=1,
                       timerFailed=0, owned=[])
            window = dict(pid=91, id=17, title="private", frame=[8, 40, 628, 752],
                          minimized=False, focused=True, changes=2)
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
            self.assertEqual([(w["id"], w["changes"]) for w in sample["windows"]], [(17, 2)])


if __name__ == "__main__":
    unittest.main()
