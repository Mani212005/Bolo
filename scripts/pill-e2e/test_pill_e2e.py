import json
import os
import shutil
import subprocess
import tempfile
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


# Stands in for the CoreGraphics calls of the JXA and records them in order.
JXA_STUBS = r"""
const log = [];
const $ = Object.assign(() => null, {
  kCGEventMouseMoved: 'move',
  kCGEventLeftMouseDown: 'left-down', kCGEventLeftMouseUp: 'left-up',
  kCGEventRightMouseDown: 'right-down', kCGEventRightMouseUp: 'right-up',
  kCGHIDEventTap: 'hid',
  CGEventCreateMouseEvent: (source, type, at, button) => ({type, x: at.x, y: at.y, button}),
  CGEventPost: (tap, e) => log.push(['post', e.type, e.x, e.y, e.button]),
});
const ObjC = {import() {}};
const delay = seconds => log.push(['delay', seconds]);
"""

JXA_DRIVER = r"""
const out = {};
for (const args of [['move', '5', '6'], ['click', '10', '20'], ['rclick', '30', '40']]) {
  log.length = 0;
  run(args);
  out[args[0]] = log.slice();
}
console.log(JSON.stringify(out));
"""


@unittest.skipUnless(shutil.which("node"), "node runs the JXA with stand-ins for CoreGraphics")
class JxaMouseTests(unittest.TestCase):
    """What the JXA posts for each pointer command, without a window server."""

    @classmethod
    def setUpClass(cls):
        with tempfile.TemporaryDirectory() as scratch:
            script = os.path.join(scratch, "jxa.js")
            with open(script, "w") as f:
                f.write(JXA_STUBS + pill_e2e.JXA + JXA_DRIVER)
            cls.posted = json.loads(subprocess.run(
                ["node", script], capture_output=True, text=True, check=True).stdout)

    def test_move_only_moves(self):
        self.assertEqual(self.posted["move"], [["post", "move", 5, 6, 0]])

    def test_click_is_the_left_button_down_then_up(self):
        self.assertEqual(self.posted["click"], [
            ["post", "move", 10, 20, 0], ["delay", 0.15],
            ["post", "left-down", 10, 20, 0], ["delay", 0.06],
            ["post", "left-up", 10, 20, 0],
        ])

    def test_right_click_is_the_right_button_down_then_up(self):
        self.assertEqual(self.posted["rclick"], [
            ["post", "move", 30, 40, 0], ["delay", 0.15],
            ["post", "right-down", 30, 40, 1], ["delay", 0.06],
            ["post", "right-up", 30, 40, 1], ["delay", 0.06],
        ])
