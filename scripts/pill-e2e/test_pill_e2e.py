import unittest
from subprocess import CompletedProcess
from unittest.mock import patch

import pill_e2e


class DesktopIdleTests(unittest.TestCase):
    def test_quiet_desktop_unblocks_the_click(self):
        with patch.object(pill_e2e, "hid_idle_seconds", return_value=3):
            pill_e2e.wait_for_quiet()

    def test_busy_desktop_times_out_before_clicking(self):
        with (
            patch.object(pill_e2e, "hid_idle_seconds", return_value=0),
            patch.object(pill_e2e.time, "monotonic", side_effect=[0, 0, 91]),
            patch.object(pill_e2e.time, "sleep"),
        ):
            with self.assertRaisesRegex(RuntimeError, "no click was sent"):
                pill_e2e.wait_for_quiet()

    def test_unavailable_system_idle_time_aborts_the_click(self):
        for result in (CompletedProcess(["ioreg"], 1, ""), CompletedProcess(["ioreg"], 0, "")):
            with (
                self.subTest(returncode=result.returncode),
                patch.object(pill_e2e, "run", return_value=result),
            ):
                with self.assertRaisesRegex(RuntimeError, "HID idle time"):
                    pill_e2e.wait_for_quiet()
