import subprocess
import time

import bromium

SPLASH = "/Pane/Window[@Name='MyApp Splash']"
READY  = "/Pane/Window[@Name='MyApp']//Button[@AutomationId='btnNew']"

def start_app(driver, args, max_wait=600):
    # Don't launch again if the app is running or still starting
    running = (driver.get_elements_by_xpath(READY)
               or driver.get_elements_by_xpath(SPLASH))
    proc = None if running else subprocess.Popen(args)

    deadline = time.monotonic() + max_wait
    while (left := deadline - time.monotonic()) > 0:
        try:
            return driver.get_element_by_xpath(
                READY, timeout_ms=int(min(left, 30) * 1000))
        except (bromium.ElementNotFoundError, bromium.StaleTreeError):
            if proc and proc.poll() not in (None, 0):
                raise RuntimeError(f"App exited with code {proc.returncode}")
    raise TimeoutError(f"App not ready after {max_wait} s")


if __name__ == "__main__":
    driver = bromium.WinDriver()
    button = start_app(driver, [r"C:\Path\MyApp.exe"])

