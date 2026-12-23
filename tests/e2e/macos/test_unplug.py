"""Offline checks for the physical reconnect oracle using recorded Aqua frames."""
import unittest

from unplug import check_fitted_placement, completed_move, reachable
from multi import visible_width


class ReconnectTests(unittest.TestCase):
    def test_reduced_tile_exposure_fails_even_if_sibling_is_recovered(self):
        errors = []
        check_fitted_placement([-1199, 950, 1200, 800], False, True, errors)
        self.assertEqual(errors, [])
        check_fitted_placement([0, 182, 1200, 800], True, False, errors)
        self.assertEqual(errors, ["reduced tile exposed before crash: [0, 182, 1200, 800]"])

    def test_operator_control_requires_released_move_of_the_same_reduced_tile(self):
        screens = [{"area": [0, 41, 1512, 941]}]
        start = dict(pid=11, id=12, frame=[0, 182, 1200, 800], moveCount=3)
        after = dict(start, frame=[80, 90, 1200, 800], moveCount=4,
                     minimized=False, mouseDown=False, titleBar=32)
        self.assertTrue(completed_move(start, after, screens))
        for change in (dict(id=13), dict(pid=14), dict(mouseDown=True), dict(moveCount=3),
                       dict(minimized=True), dict(frame=start["frame"]),
                       dict(frame=[80, 90, 1200, 799]), dict(frame=[-1199, 950, 1200, 800])):
            self.assertFalse(completed_move(start, dict(after, **change), screens), change)

    def test_reconnected_park_is_not_reachable(self):
        screens = [{"area": [0, 41, 1512, 941]}, {"area": [1512, 30, 2560, 1410]}]
        self.assertTrue(reachable([760, 41, 752, 941], screens, 28))
        self.assertTrue(reachable([1512, 30, 1920, 952], screens, 28))
        parked = [4071, 1408, 2544, 944]
        self.assertEqual(visible_width(parked, screens[1]["area"]), 1)
        self.assertFalse(reachable(parked, screens, 28))

    def test_changed_width_exposes_forty_columns(self):
        desktop = [0, 0, 1512, 982]
        self.assertEqual(visible_width([-2543, 950, 2544, 941], desktop), 1)
        self.assertEqual(visible_width([-462, 950, 502, 941], desktop), 40)
        self.assertEqual(visible_width([-501, 950, 502, 941], desktop), 1)

    def test_title_bar_above_work_area_is_inaccessible(self):
        self.assertFalse(reachable([100, 22, 700, 700], [{"area": [0, 41, 1512, 941]}], 28))


if __name__ == "__main__":
    unittest.main()
