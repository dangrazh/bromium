"""Opt-in live test of scan_desktop: BROMIUM_LIVE_TESTS=1, installed development wheel.

Reads the whole desktop into a temporary directory, which is deleted afterwards.
"""
import gc
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest


def section(report, title):
    """Text between a '--- title ---' line and the next section."""
    match = re.search(rf"^--- {title} ---$(.*?)(?=^--- |\Z)", report, re.M | re.S)
    return match.group(1) if match else ""


@unittest.skipUnless(os.environ.get("BROMIUM_LIVE_TESTS") == "1", "requires interactive Windows desktop")
class DesktopScanLiveTests(unittest.TestCase):
    def setUp(self):
        import bromium
        self.bromium = bromium
        self.directory = tempfile.TemporaryDirectory()
        bromium.set_log_directory(self.directory.name)
        self.fixture = subprocess.Popen(
            [sys.executable, "-u", str(Path(__file__).with_name("incremental_fixture.py"))],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self.titles = json.loads(self.fixture.stdout.readline())["titles"]

    def tearDown(self):
        try:
            self.fixture.stdin.write('{"command":"quit"}\n')
            self.fixture.stdin.flush()
            self.fixture.communicate(timeout=5)
        except (BrokenPipeError, subprocess.TimeoutExpired):
            self.fixture.kill()
            self.fixture.wait(timeout=5)
        # Release the log file so that its directory can be deleted.
        self.bromium.set_log_file(os.devnull)
        self.directory.cleanup()

    def scan(self, **arguments):
        started = time.perf_counter()
        result = self.bromium.scan_desktop(**arguments)
        print(f"{time.perf_counter() - started:.1f} s, elements={result.element_count} "
              f"complete={result.complete} drivers={result.driver_count} "
              f"not_cached={result.not_cached_count} missing={result.missing_count}")
        for file in (result.snapshot_file, result.reconciliation_file):
            self.assertEqual(Path(file).parent, Path(self.directory.name))
        return (result, Path(result.snapshot_file).read_text(encoding="utf-8"),
                Path(result.reconciliation_file).read_text(encoding="utf-8"))

    def test_files_reconciliation_and_live_tree(self):
        title = self.titles[0]
        driver = self.bromium.WinDriver(timeout_ms=10000, window_title=title)
        result, snapshot, report = self.scan()
        self.assertEqual(result.driver_count, 1)
        # Nested below its window, which is below the desktop.
        self.assertRegex(snapshot, rf'(?m)^  \w+ name="{title}".*\n(    .*\n)*?    Button name="Before"')
        self.assertIn('Button name="Before"', section(report, "NOT READ YET"))
        self.assertGreater(result.not_cached_count, 0)
        # The scan must not have filled in the live tree.
        self.assertFalse(any(e.name == "Before" for e in driver.snapshot_elements()))

        self.assertEqual(driver.get_element_by_xpath("//Button[@Name='Before']").name, "Before")
        after, snapshot, report = self.scan()
        self.assertNotEqual(after.snapshot_file, result.snapshot_file)
        self.assertIn('Button name="Before"', snapshot)
        self.assertNotIn('Button name="Before"', report)

    def test_without_driver_from_another_thread(self):
        gc.collect()
        results = []
        thread = threading.Thread(target=lambda: results.append(self.scan()))
        thread.start()
        ticks = 0
        while thread.is_alive():  # the GIL is released while scanning
            ticks += 1
            time.sleep(0.01)
        thread.join()
        result, _, report = results[0]
        self.assertGreater(ticks, 5)
        self.assertEqual((result.driver_count, result.missing_count), (0, 0))
        self.assertIn("There is no WinDriver", report)

    def test_timeout_still_writes_a_partial_snapshot(self):
        for timeout_ms in (300, 600, 1200, 2400):
            try:
                result, snapshot, _ = self.scan(timeout_ms=timeout_ms)
                break
            except self.bromium.AutomationError:  # not even the desktop yet
                continue
        else:
            self.fail("desktop never responded")
        if not result.complete:
            self.assertIn("[INCOMPLETE: \"time limit reached\"]", snapshot)


if __name__ == "__main__":
    unittest.main(testRunner=unittest.TextTestRunner(stream=sys.stdout, verbosity=2))
