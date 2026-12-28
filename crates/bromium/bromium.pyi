"""
Type stubs for the bromium module.

bromium is a Python library for Windows UI Automation built on Rust + PyO3.
It provides programmatic access to UI elements via the Windows UI Automation API.
"""

from typing import Optional

# ─── Exceptions ───────────────────────────────────────────────────────────────

class ElementNotFoundError(Exception):
    """Raised when a UI element cannot be located (by xpath, coordinates, or runtime ID)."""
    ...

class AutomationError(Exception):
    """Raised when a UI Automation operation fails (click, send_keys, set_value, etc.)."""
    ...

class TreeConstructionError(TimeoutError):
    """Raised when initial desktop membership cannot be acquired within 120 seconds."""
    ...

class StaleTreeError(TimeoutError):
    """Query, refresh or application discovery could not establish usable coverage.

    Diagnostic attributes are populated on errors raised by driver operations.
    """
    reason: str
    scope: Optional[str]
    revision: int
    coverage: str

# ─── Enums ────────────────────────────────────────────────────────────────────

class LogLevel:
    """Log level enumeration for controlling logging verbosity."""
    Error: LogLevel
    Warn: LogLevel
    Info: LogLevel
    Debug: LogLevel
    Trace: LogLevel
    Off: LogLevel

# ─── Module-level functions ───────────────────────────────────────────────────

def init_logging(
    log_path: Optional[str] = None,
    log_level: Optional[str] = None,
    enable_console: Optional[bool] = None,
    enable_file: Optional[bool] = None,
) -> None:
    """
    Initialize the bromium logging system.

    Args:
        log_path: Directory for log files. Defaults to %USERPROFILE%/.bromium,
            with a temporary-directory fallback if unavailable.
        log_level: Case-insensitive Off/Error/Warn/Info/Debug/Trace string.
            None or an unrecognized string uses Info. Enum objects are not accepted.
        enable_console: Enable console output. Defaults to False.
        enable_file: Enable file output. Defaults to True.

    Initialization opens a timestamped log file even with file output disabled.
    File setup failures are reported to stderr, not raised as Python exceptions.
    """
    ...

def get_version() -> str:
    """Get the current bromium version string."""
    ...

def get_log_file() -> str:
    """Get the log path, opening a default file if necessary; empty string on failure."""
    ...

def set_log_file(log_file: str) -> None:
    """
    Set the full path for the log file. Creates parent directories if needed.

    Args:
        log_file: Full path to the log file.
    """
    ...

def get_log_level() -> str:
    """Get the current logging level as a string."""
    ...

def set_log_level(log_level: str) -> None:
    """
    Set the logging level.

    Args:
        log_level: Case-insensitive Off/Error/Warn/Info/Debug/Trace string.
            Unknown strings select Info; LogLevel objects are not accepted.
    """
    ...

def set_log_directory(log_directory: str) -> None:
    """
    Set a custom directory for log files. A timestamped log file will be created.

    Args:
        log_directory: Directory path where log files should be created.
    """
    ...

def enable_console_logging(enable: bool) -> None:
    """Enable or disable console logging."""
    ...

def enable_file_logging(enable: bool) -> None:
    """Enable or disable file logging."""
    ...

def reset_log_file() -> None:
    """Truncate the current file; ValueError if none is set, OSError on I/O failure."""
    ...

def log(message: str) -> None:
    """Log a message at the INFO level."""
    ...

def scan_desktop(timeout_ms: Optional[int] = None) -> DesktopScan:
    """
    Read every element on the desktop and write two text files to the directory
    of the current log file (by default %USERPROFILE%/.bromium):

    - ``bromium_desktop_*.txt``: the complete UI tree.
    - ``bromium_reconciliation_*.txt``: for each WinDriver alive in this process,
      the snapshot elements its live tree does not have, and why.

    Needs no driver object. The live trees are only read, never updated by it.
    The files contain the names of all elements, and so text shown on screen.

    Args:
        timeout_ms: Time limit for reading the desktop; None uses 120000. What was
            read by then is still written, and ``complete`` is False. Comparing
            can take a few more seconds per driver.

    Raises:
        AutomationError: Not even the desktop itself could be read.
        OSError: A file could not be written.
    """
    ...

class DesktopScan:
    """Files and key figures of one ``scan_desktop`` call."""

    @property
    def snapshot_file(self) -> str:
        """Full path of the desktop snapshot."""
        ...

    @property
    def reconciliation_file(self) -> str:
        """Full path of the comparison with the live trees."""
        ...

    @property
    def element_count(self) -> int:
        """Number of elements in the snapshot."""
        ...

    @property
    def complete(self) -> bool:
        """False if some elements could not be read, or not before the timeout."""
        ...

    @property
    def driver_count(self) -> int:
        """Number of live trees compared; 0 if there is no WinDriver."""
        ...

    @property
    def not_cached_count(self) -> int:
        """Snapshot elements absent from a live tree for any reason, over all drivers."""
        ...

    @property
    def missing_count(self) -> int:
        """Those absent although the live tree counts as complete and up to date there."""
        ...
    
# ─── Element ──────────────────────────────────────────────────────────────────

class Element:
    """
    A UI element discovered via the Windows UI Automation API.

    Properties are captured metadata, not live views; query again to obtain new values.
    Actions resolve live identity and release the GIL during provider calls. They
    are synchronous and have no enforced execution deadline: query timeouts do
    not cancel an action already running in COM.

    Missing or ambiguous provider identities are retained as snapshot-only
    occurrences. Actions on them, or on handle-less descendants whose identity
    depends on them, raise ElementNotFoundError. Refresh never re-identifies them
    using a name, rectangle, or sibling position.

    Driver-created elements retain an internal lifetime token and invalidate the
    affected cache after actions, including failed actions. Manual construction
    remains supported: a supplied HWND must match runtime_id; without a HWND,
    legacy runtime-ID search is used. Manual elements do not own a tree service
    or directly invalidate any driver; use events, a new query, or scoped refresh.
    """

    def __init__(
        self,
        name: str,
        xpath: str,
        handle: int,
        control_type: str,
        runtime_id: list[int],
        bounding_rectangle: tuple[int, int, int, int],
    ) -> None: ...

    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: "Element") -> bool: ...
    def __hash__(self) -> int:
        """Hash occurrence identity, including the full parent identity chain to
        the native anchor for captured handle-less elements, as used by equality.
        Names, bounds and row/sibling order do not affect identity. Not a lifetime check.
        Manual construction does not infer ancestor context.
        Snapshot-only occurrences include a token replaced on fresh observation.
        """
        ...

    # ─── Properties ───────────────────────────────────────────────────────

    @property
    def name(self) -> str:
        """The name of the UI element."""
        ...

    @property
    def xpath(self) -> str:
        """Reusable generated XPath for coordinate hits, or caller-provided XPath.
        Check xpath_status. Metadata-only elements may have no locator (empty string).
        Generated selectors never use runtime IDs, HWNDs or NodeKey.
        """
        ...

    @property
    def xpath_status(self) -> str:
        """'candidate' (unverified), 'snapshot_unique', 'provided', or 'unavailable'.
        Snapshot uniqueness never guarantees future UI stability.
        """
        ...

    @property
    def resolution(self) -> str:
        """How get_element_by_coordinates located the element: 'point' (bottom-up
        provider ancestry) or 'point_fallback_scoped' (top-down capture of the
        window under the point after the bottom-up ancestry failed). Empty for
        elements found any other way.
        """
        ...

    @property
    def handle(self) -> int:
        """The native window handle (HWND) of this element."""
        ...

    @property
    def control_type(self) -> str:
        """The UI Automation control type (e.g. "Button", "Edit", "Window")."""
        ...

    @property
    def runtime_id(self) -> list[int]:
        """Unmodified provider runtime ID; may be ambiguous even with handle. Not permanent."""
        ...

    @property
    def bounding_rectangle(self) -> tuple[int, int, int, int]:
        """The bounding rectangle as (left, top, right, bottom)."""
        ...

    # ─── Actions ──────────────────────────────────────────────────────────

    def close(self) -> None:
        """Request closure through this live element's UIA Window pattern.

        Capability is checked at invocation, not inferred from control_type.
        Never closes an ancestor or falls back to keyboard input/process termination.
        Returns None when the provider call succeeds, not proof that the window
        has disappeared; application prompts or refusal may require user action.
        Driver-attached elements invalidate affected coverage automatically.
        Releases the GIL, but like other actions has no enforced execution timeout.

        Raises:
            ElementNotFoundError: Live identity cannot be resolved or was replaced.
            AutomationError: Window pattern unsupported, or provider lookup/closure failed.
        """
        ...

    def send_click(self) -> None:
        """
        Send a click to the element.

        Uses Invoke, then SelectionItem if supported; otherwise clicks at the
        live element center.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the click action fails.
        """
        ...

    def send_double_click(self) -> None:
        """
        Send a double-click to the element center.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def send_right_click(self) -> None:
        """
        Send a right-click to the element center.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def hold_click(self, holdkeys: str) -> None:
        """
        Click the element while holding modifier keys.

        Args:
            holdkeys: Modifier keys to hold (e.g. "ctrl", "shift", "alt").

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def send_keys(self, keys: str) -> None:
        """
        Send keyboard input to the element.

        Special keys use ``{}`` syntax: ``{ctrl}{alt}{delete}``, ``{shift}{home}``.
        Group keys with ``()``: ``{ctrl}(AB)`` sends Ctrl+A then Ctrl+B.
        Escape braces/parens: ``{{}Hi{}}`` types ``{Hi}``.

        For plain text without special keys, prefer ``send_text()`` instead.

        Args:
            keys: The key sequence to send.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def send_text(self, text: str) -> None:
        """
        Send plain text to the element.

        Uses the Value pattern if supported, otherwise falls back to
        simulated key strokes with a 20ms interval.

        Args:
            text: The text to type into the element.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def hold_send_keys(self, holdkeys: str, keys: str, interval: int) -> None:
        """
        Send keys while holding modifier keys with a custom interval.

        Args:
            holdkeys: Modifier keys to hold (e.g. "ctrl", "shift").
            keys: The keys to send while holding modifiers.
            interval: Interval in milliseconds between keystrokes.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If the action fails.
        """
        ...

    def show_context_menu(self) -> None:
        """
        Show the context menu for this element.

        Raises:
            ElementNotFoundError: If the element cannot be located.
            AutomationError: If showing the context menu fails.
        """
        ...

# ─── ElementIterator ──────────────────────────────────────────────────────────

class ElementIterator:
    """Iterator over Element objects. Returned by ``WinDriver.__iter__()``."""

    def __iter__(self) -> "ElementIterator": ...
    def __next__(self) -> Element: ...
    def __len__(self) -> int: ...

# ─── WinDriver ────────────────────────────────────────────────────────────────

class WinDriver:
    """
    The main driver for interacting with the Windows UI Automation tree.

    Construct with a timeout (used as the default retry duration for element
    lookups) and an optional window-title filter to scope the tree.

    Supports Python collection protocols:
        - ``len(driver)`` — cached count in scope, possibly incomplete/stale
        - ``for elem in driver`` — iterate a cached snapshot without acquisition
        - ``xpath in driver`` — coverage-aware query; may raise stale/invalid errors

    Serialize shared-driver calls with a Python lock. Overlapping mutable calls
    can raise RuntimeError (already borrowed). Separate drivers own separate services.
    """

    def __init__(self, timeout_ms: Optional[int] = None, window_title: Optional[str] = None) -> None:
        """
        Create a driver with shallow desktop membership and lazy descendants.

        Args:
            timeout_ms: Query and launch/activate budget in milliseconds; None is
                120000. This does not change the initial 120-second startup budget.
            window_title: Case-sensitive top-level title substring scope; None is
                unscoped. Startup is shallow regardless of scope; descendants are lazy.

        Raises:
            TreeConstructionError: If the UI tree cannot be built within 120 seconds.
        """
        ...

    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> ElementIterator: ...
    def __contains__(self, xpath: str) -> bool: ...

    @property
    def tree_status(self) -> str:
        """Requested scope plus service-wide revision, dirty/unobserved counts and errors per dirty region.

        Counts describe the whole cache, not just the configured title scope.
        """
        ...

    def snapshot_elements(self) -> list[Element]:
        """Return the latest cached elements in scope without waiting or acquisition.

        Metadata is a snapshot, not a live property view. Inspect tree_status for
        incomplete coverage. len/iteration/element_count also inspect cached data.
        """
        ...

    # ─── Properties ───────────────────────────────────────────────────────

    @property
    def timeout_ms(self) -> int:
        """Query and launch/activate budget in milliseconds; not an action timeout."""
        ...

    @timeout_ms.setter
    def timeout_ms(self, value: int) -> None: ...

    @property
    def tree_timeout_secs(self) -> int:
        """Manual refresh and provider-job budget in seconds (default: 120).

        A query still uses timeout_ms; an in-progress COM call cannot be interrupted.
        """
        ...

    @tree_timeout_secs.setter
    def tree_timeout_secs(self, value: int) -> None: ...

    @property
    def element_count(self) -> int:
        """Cached element count in the configured scope; may be incomplete/stale."""
        ...

    @property
    def window_title(self) -> Optional[str]:
        """Case-sensitive title substring scope. Setting None clears it.

        Changing this property requests a new view; the next query validates it.
        """
        ...

    @window_title.setter
    def window_title(self, value: Optional[str]) -> None: ...

    # ─── Element lookup ───────────────────────────────────────────────────

    def get_element_by_coordinates(self, x: int, y: int, *, verify_xpath: bool = False, resolve_xaml_overlays: bool = True) -> Element:
        """
        Find the UI element at the given screen coordinates.

        Resolves popup/menu windows through bounded UIA point discovery and
        captures immediate children along the hit ancestry, not unrelated
        window descendants. A separate point worker bypasses background captures. All work
        shares the query deadline. A popup/window change during lookup raises
        StaleTreeError instead of selecting a control underneath the dismissed menu.

        An identity-less target with an identifiable immediate parent can be
        returned after unique live UIA sibling comparison and revalidation.
        It remains snapshot-only: actions are unavailable, its locator is a
        candidate, and verify_xpath=True raises StaleTreeError without a scan.
        Invalidation aborts this lookup rather than retrying with a new identity.

        Args:
            x: The x screen coordinate.
            y: The y screen coordinate.
            resolve_xaml_overlays: Reconcile known XAML Light Dismiss overlays
                over a menu bar to a unique live-validated menu heading. Default
                True is logical locator discovery, not physical click-target
                detection. False disables only this reconciliation; provider
                ancestry inconsistencies may still raise StaleTreeError.
            verify_xpath: Force a fresh full-desktop scan before generating the
                locator, ignoring window_title only for scan/uniqueness scope.
                Uses the same timeout_ms deadline, retains the original target,
                and fails if full coverage or uniqueness cannot be established.

        If the hit's provider ancestry cannot be established bottom-up (missing
        or ambiguous identity, ancestry not reaching the desktop, repeated
        invalidation), the top-level window under the point is recaptured
        top-down within the same timeout_ms and the hit element is relocated
        there by identity, or by an exact property match if it has none.
        Element.resolution reports which route was used.

        Returns:
            The exposed element or narrowly reconciled logical target in the
            native window under the point. A logical menu heading may be behind
            a light-dismiss input layer; clicking there can dismiss the menu.
            A reusable XPath using a semantic window anchor and preferring a unique
            nonempty Name over AutomationId (also for the window anchor),
            with structural fallback where siblings were enumerated. Partial
            coverage yields xpath_status='candidate', explicitly unverified.
            verify_xpath=True yields 'snapshot_unique' or raises an error.
            Titles, language, AutomationIds and layout must remain compatible
            when the XPath is used in a later session.

        Raises:
            ElementNotFoundError: If no exposed element is found, or the native
                window under the point is outside the configured title scope.
            StaleTreeError: If relevant coverage cannot be repaired by timeout_ms.
                Also raised if the hit ancestry has missing/ambiguous identity
                and the scoped top-down fallback cannot relocate the element;
                the reason then contains both failures.
                Full-scan verification also fails if the original target vanishes.
            TreeConstructionError: No reusable selector can be constructed
                (for example, indistinguishable application windows).
        """
        ...

    def get_element_by_xpath(self, xpath: str, timeout_ms: Optional[int] = None) -> Element:
        """
        Find a single element by XPath.

        Repair relevant dirty/unobserved coverage incrementally, even for a cached
        hit. Queueing, repair and no-match retries share one deadline. None uses
        the driver default. Zero never waits and raises StaleTreeError if dirty.

        Args:
            xpath: The XPath locator string.
            timeout_ms: Per-call timeout override in milliseconds, or None to
                use the driver default.

        Returns:
            The matching Element.

        Raises:
            ElementNotFoundError: If no element matches after the timeout.
            StaleTreeError: If relevant coverage is still stale at the deadline.
            ValueError: If the XPath expression is invalid.
        """
        ...

    def get_elements_by_xpath(self, xpath: str) -> list[Element]:
        """
        Find all elements after relevant incremental repair within timeout_ms.
        StaleTreeError and ValueError are never converted into an empty list.
        Clean absence returns immediately; it does not wait for a match to appear.

        Args:
            xpath: The XPath locator string.

        Returns:
            A list of matching Elements. Returns an empty list if none match.
        """
        ...

    def find_elements(
        self,
        control_type: Optional[str] = None,
        name: Optional[str] = None,
    ) -> list[Element]:
        """
        Find elements matching optional filters.

        Filters are case-insensitive substring matches applied to all
        elements in scope after coverage repair. StaleTreeError propagates on expiry.

        Args:
            control_type: Filter by control type (e.g. "Button", "Edit").
            name: Filter by element name.

        Returns:
            All matching elements. Returns an empty list if none match.

        Examples:
            >>> driver.find_elements(control_type="Button")
            >>> driver.find_elements(name="Save")
            >>> driver.find_elements(control_type="Edit", name="Search")
        """
        ...

    # ─── Actions ──────────────────────────────────────────────────────────

    def get_cursor_pos(self) -> tuple[int, int]:
        """
        Get the current mouse cursor position.

        Returns:
            A tuple of (x, y) screen coordinates.
        """
        ...

    def refresh_region(self, element: Element, timeout_ms: Optional[int] = None) -> None:
        """Request subtree repair by occurrence identity in this driver's cache; scope is unchanged.

        Raises StaleTreeError when its coverage cannot be repaired by the deadline,
        or ValueError if the element is no longer cached by this driver.
        None uses driver.timeout_ms, not tree_timeout_secs. This method looks up
        runtime ID, handle and native-ancestor context, not the originating
        Python object's service/incarnation token.
        """
        ...

    def refresh(self, window_title: Optional[str] = None) -> None:
        """
        Refresh the UI tree by re-scanning the current window state.

        Reconciles desktop membership and incrementally repairs windows in scope.
        A title override persists only on success. Clear the scope by assigning
        window_title = None. Unaffected cached windows remain in the shared store.

        Args:
            window_title: Optional title to filter by. If None, uses the
                stored window_title (if any), or repairs all windows separately.

        Raises:
            StaleTreeError: If coverage remains stale at the tree_timeout_secs deadline.
        """
        ...

    def refresh_ui_tree(self, window_title: Optional[str] = None) -> None:
        """Compatibility alias for refresh(), with identical scope/error behavior."""
        ...

    def pretty_print_ui_tree(self) -> None:
        """Print the cached scoped UI tree without provider acquisition."""
        ...

    def get_screen_context(self) -> "ScreenContext":
        """
        Get information about all connected display screens.

        Returns:
            A ScreenContext containing all screen metadata.

        Raises:
            RuntimeError: Display enumeration failed or no screens were found.
        """
        ...

    def take_screenshot(self) -> str:
        """
        Take a PNG screenshot of the primary monitor.

        Saved under %TEMP%/bromium_screenshots; not a combined multi-monitor capture.

        Returns:
            The file path of the saved screenshot.

        Raises:
            AutomationError: If taking the screenshot fails.
        """
        ...

    def launch_or_activate_app(self, app_path: str, xpath: str) -> Element:
        """
        Launch or activate an application.

        Discover the first XPath match within the configured title scope and
        request focus on that live element. Discovery does not match executable
        names/process IDs. Only a clean no-match launches ``app_path`` once, then
        waits for an XPath match. A locator missing an existing app can duplicate it.
        Discovery validates descendant coverage, not just cached membership.
        Only a clean no-match permits launch. Discovery, process creation,
        polling and activation share timeout_ms; configured scope is preserved.
        A timed-out OS/COM operation already started may still finish later.

        Args:
            app_path: Executable path or name resolved by the OS; no argument list
                or shell command parsing is provided by this API.
            xpath: XPath identifying an element in the application window.

        Returns:
            The Element matching the provided XPath.

        Raises:
            ValueError: Invalid XPath, before any launch.
            StaleTreeError: Discovery coverage is still stale/incomplete.
            TimeoutError: The operation deadline expired outside stale discovery.
            AutomationError: If launch/activation fails.
        """
        ...

# ─── ScreenInfo ───────────────────────────────────────────────────────────────

class ScreenInfo:
    """Information about a single display screen."""

    def __init__(
        self,
        id: int,
        name: str,
        friendly_name: str,
        x: int,
        y: int,
        width: int,
        height: int,
        width_mm: int,
        height_mm: int,
        rotation: float,
        scale_factor: float,
        frequency: float,
        is_primary: bool,
    ) -> None: ...

    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...

    @property
    def id(self) -> int:
        """Unique identifier associated with the display."""
        ...

    @property
    def name(self) -> str:
        """The display name."""
        ...

    @property
    def friendly_name(self) -> str:
        """The display friendly name."""
        ...

    @property
    def x(self) -> int:
        """The display x coordinate."""
        ...

    @property
    def y(self) -> int:
        """The display y coordinate."""
        ...

    @property
    def width(self) -> int:
        """The display pixel width."""
        ...

    @property
    def height(self) -> int:
        """The display pixel height."""
        ...

    @property
    def width_mm(self) -> int:
        """The width of the display in millimeters. May be 0."""
        ...

    @property
    def height_mm(self) -> int:
        """The height of the display in millimeters. May be 0."""
        ...

    @property
    def rotation(self) -> float:
        """Screen rotation in clock-wise degrees (0, 90, 180, 270)."""
        ...

    @property
    def scale_factor(self) -> float:
        """Output device's pixel scale factor."""
        ...

    @property
    def frequency(self) -> float:
        """The display refresh rate."""
        ...

    @property
    def is_primary(self) -> bool:
        """Whether this is the primary display."""
        ...

# ─── ScreenContext ────────────────────────────────────────────────────────────

class ScreenContext:
    """
    Information about all display screens in the system.

    Captures connected displays on construction; properties do not update live.
    Raises RuntimeError on enumeration failure or if no displays exist.
    """

    def __init__(self) -> None: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...

    @property
    def primary_screen(self) -> ScreenInfo:
        """The primary display, or the first display if none is flagged primary."""
        ...

    @property
    def screens(self) -> list[ScreenInfo]:
        """List of all available display screens."""
        ...

# ─── Legacy class (use module-level functions instead) ────────────────────────

class Bromium:
    """
    Legacy configuration namespace. Prefer module-level functions instead.

    For example, use ``bromium.init_logging(...)`` rather than
    ``Bromium.init_logging(...)``.
    """

    @staticmethod
    def init_logging(
        log_path: Optional[str] = None,
        log_level: Optional[str] = None,
        enable_console: Optional[bool] = None,
        enable_file: Optional[bool] = None,
    ) -> None: ...

    @staticmethod
    def get_win_driver(timeout_ms: Optional[int] = None, window_title: Optional[str] = None) -> WinDriver: ...

    @staticmethod
    def get_version() -> str: ...

    @staticmethod
    def get_log_file() -> str: ...

    @staticmethod
    def set_log_file(log_file: str) -> None: ...

    @staticmethod
    def get_log_level() -> str: ...

    @staticmethod
    def set_log_level(log_level: str) -> None: ...

    @staticmethod
    def set_log_directory(log_directory: str) -> None: ...

    @staticmethod
    def enable_console_logging(enable: bool) -> None: ...

    @staticmethod
    def enable_file_logging(enable: bool) -> None: ...

    @staticmethod
    def reset_log_file() -> None: ...
