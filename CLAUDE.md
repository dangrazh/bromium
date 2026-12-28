# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A Rust workspace (edition 2024, resolver 3) with two user-facing products built on the Windows UI Automation COM API:

1. **`bromium`** — a PyO3/maturin Python extension module (`import bromium`) for automating Windows desktop apps.
2. **`uiexplore`** — an eframe/egui desktop app (inspect.exe-like) for browsing the live desktop UI tree and testing XPath locators.

Everything is Windows-only and COM-bound; most code paths cannot be exercised on other platforms.

## Commands

```powershell
cargo build                       # whole workspace
cargo build --release
cargo build --profile release-with-debug   # release + debug symbols
cargo test                        # unit tests (all in-crate #[cfg(test)] modules)
cargo test -p uitree              # single crate
cargo test -p xmlutil test_eval_xpath      # single test by name
cargo clippy --all-targets
cargo fmt

cargo run -p uiexplore            # launch the UI Explore desktop app
```

Python extension (from `crates/bromium`, with the local venv activated):

```powershell
maturin develop                   # build + install into the active venv
maturin build --release
python tests/app_start_danipc.py  # the ad-hoc integration scripts live in tests/ and examples/
```

`ci.ps1 -Patch | -Minor` is the release pipeline: bumps `crates/bromium/Cargo.toml` version, `cargo build --release`, `git add . && git commit`, then `maturin develop`/`build --release`/`publish`. It hardcodes the workspace path and expects a venv at `crates/bromium/.py03venv312`. **It commits everything in the working tree (untracked files included) and publishes to PyPI — never run it to "just build".**

Rust tests are all in-crate; there are no Rust integration tests (`crates/bromium/tests/fixture_launcher.rs` is a helper executable for the Python suite). The Python tests in `crates/bromium/tests/` run against an installed development wheel (except `test_point_capture_live.py`, which needs none):

- `test_api_contract.py` is offline and checks `bromium.pyi` against the built module.
- The other `test_*.py` files, and `crates/uiexplore/tests/test_gui_live.py`, drive a live desktop and are opt-in via `BROMIUM_LIVE_TESTS=1` (or `--live` for `test_app_start_incremental.py`).
- See `crates/bromium/tests/README_INCREMENTAL.md` for setup and exact commands. The remaining scripts there and in `examples/` are run by hand against real applications.

## Crate graph

```
bromium (cdylib+rlib, PyO3)               ─┬─> uitree ─┬─> xmlutil
                                           │           ├─> winevent-monitor ──> bromium-common
                                           │           └─> bromium-common
                                           ├─> screen-capture
                                           └─> bromium-common
uiexplore (bin)                           ─┬─> uitree
                                           ├─> xmlutil
                                           └─> bromium-common
```

- **`bromium-common`** — shared primitives: `get_ui_automation_instance()` (the single `UIAutomation` entry point), `RuntimeIdFilter`, `execute_with_timeout`, `format_runtime_id` / `format_runtime_id_dotted` (canonical `"1-2-3"` formatting, `"0-0-0-0"` for empty), `rectangle`.
- **`uitree`** — owns the cached UI tree: capture, event-driven invalidation and repair, queries, and coordinate lookup. Both products go through its `TreeService`.
- **`xmlutil`** — XML serialization, XPath evaluation (`xee-xpath` + `xot`/`roxmltree`), and XPath *generation* from a runtime ID.
- **`screen-capture`** — standalone Win32 screenshot/monitor/window/video capture library.
- **`winevent-monitor`** — polling wrapper over `win_event_hook`; `check_for_events()` drains queued WinEvents. Used by `TreeService`'s event thread to invalidate regions.
- **`uiexplore`** — the GUI. The window opens immediately on an empty tree and fills in as `TreeService` publishes.

## Core architecture

Background on the design: root `README.md` ("Tree state and freshness") and `bromium_docs_for_agents/done/TREE_INCREMENTAL_*.md`.

### `TreeService` owns the tree (`uitree/src/service.rs`)

Each `WinDriver` and the UI Explore app holds a `TreeService`. Clones share one controller and one committed tree. It runs:

- **One capture worker thread**, which owns the COM objects used for capture and repairs one dirty region at a time through the `Capture` trait (`capture.rs`). Tests substitute fakes via `TreeService::with_capture`.
- **One event thread**, which turns UIA and WinEvent notifications into dirty regions. Event callbacks must read cached properties only, never call back into the live provider.

Rules that keep it correct:

- Mark regions through `invalidate*` / `request_*` (internally `mark`), choosing the narrowest `CaptureKind`: `Properties`, `Children`, `Observed` (refresh only what was already read) or `Subtree` (read everything; for queries and explicit requests, never for events). A desktop-root request is always reduced to `Children`; never walk the whole desktop as one subtree.
- `mark` coalesces events for 20 ms. Each repair is tagged with an epoch, so events that arrive during a capture leave the region dirty.
- Startup captures top-level windows only. Descendants stay *unobserved* until a query or GUI expansion needs them. `Observation.children == None` means "not enumerated", which is different from an empty list.
- Queries expire coverage by age: desktop membership after 2 s, queried windows after 30 s.
- Failed repairs back off per region: 1, 2, 4 … 60 s in the background, at most 5 s while a query or expanded GUI branch needs the region. A new query retries within 1 s of the last failure; explicit refreshes (`refresh`, `request_region`) retry at once and reset the count, so never call them per frame (`request_children` is safe). Events never shorten a backoff.
- `event_scope.rs` decides which region an event affects; keep it free of locks and provider calls. Newly added elements are not cached, so the event thread (not the callback) looks up their parent and re-lists only that.
- Events that arrive during a capture are kept apart from it (`Dirty::again`, `State::uncached`) and repaired individually afterwards. Merging them into the running capture would make a busy window repeat full reads forever.
- Never hold the state lock across a provider call, or while copying or rebuilding the tree: event callbacks and all readers wait on it.
- `State::tree` is an `Arc<UITree>` that is replaced, never modified. Publish through `build_unlocked`: it builds from the current tree without the lock, then retries if another thread published meanwhile (after two attempts it builds under the lock, so it always finishes). Its `check` runs again under the publishing lock; put every validity condition there.
- An element that vanishes mid-capture (`UIA_E_ELEMENTNOTAVAILABLE`) must not fail the whole capture. `capture_children.rs` lists the parent's children once more, then records a `MembershipGap`: `Skipped` (usable, but locators there are not certified unique) or `Truncated` (stays unobserved; only that node is retried). Other errors still abort. Windows describes this code as "An event was unable to invoke any of the subscribers".

### Reads are deadline-bound and fail closed

`ensure`, `ensure_query`, `ensure_region`, `membership` and `refresh` take an `Instant` deadline and wait for the required coverage. If it is still dirty or unobserved at the deadline they return `StaleTree`, which Python sees as `StaleTreeError`. Stale coverage must never be reported as "not found". `snapshot` and `cached_view` return cached state without waiting.

`WinDriver::get_element_by_xpath` validates coverage and queries in a loop until a match or the deadline. `ensure_query` narrows the capture to matching windows only when the XPath is a provably downward absolute path (`absolute_window_prefix`); any other expression, such as `//Button`, needs the driver's whole scope (`window_title`, or every window). This is the main performance lever for callers.

Pass one deadline through every step of an operation instead of starting a new timeout per step.

### `UITree` is the committed model (`uitree/src/uiexplore_xml.rs`)

- `tree: UITreeMap<SaveUIElement>` is the canonical state. Node indices are monotonic and never reused; removal reclaims storage, so check `has_node` / `try_node` before using a held index.
- `xml_dom_tree`, `ui_elements` and `runtime_indices` are projections rebuilt from it. Never edit them independently.
- `coverage` and `partial_membership` record what has actually been observed.

Change the tree only through `commit` (`with_commit` for the shared tree), which validates an `Observation`, applies it to a clone, rebuilds the projections and then publishes with a new `revision`. A failed commit leaves the old tree intact.

XPath runs against `xml_dom_tree`. The parsed document is cached per thread in `xmlutil::xpath_eval` and keyed by the XML text, so it needs no manual invalidation.

`get_all_elements_xml` / `get_all_elements_par_xml` are compatibility entry points used only by the `uitree` binary. Use `TreeService` in new code.

### Element identity is not just the runtime ID

`ElementIdentity` combines runtime ID, native window handle and, for handle-less elements, the parent chain up to the nearest native anchor. Runtime IDs alone can be ambiguous. Elements with missing or duplicate identity get a snapshot-only `occurrence` token: they can be inspected, but actions on them must fail rather than guess. Never re-identify an element by name, bounds or sibling position, and never put `NodeKey`, runtime IDs or handles in a reusable locator.

Actions in `windriver.rs` re-resolve the live element through the service and then invalidate the affected region (`ActionInvalidation`). New actions should do the same.

### Coordinate lookup (`uitree/src/point*.rs`)

`point.rs` hit-tests bottom-up and captures only the ancestors of the hit and their immediate children, on its own bounded worker so it does not queue behind the capture worker. The `point_*.rs` files are its submodules, covering menus and XAML overlays, WebView hosts, elements without identity, the fallback, and diagnostics.

- `resolve_point_with_fallback` (Python) may recapture the whole window top-down when provider ancestry is broken. It is too expensive for hover tracking.
- `resolve_point` (UI Explore) never falls back.
- Ambiguous or changed targets return an error, never a best guess.

### Diagnostic desktop scan (`uitree/src/desktop_scan.rs`, `reconcile.rs`)

`bromium.scan_desktop()` reads the whole desktop with its own worker threads and compares it with the tree of every live driver (weak registry in `bromium/src/desktop_scan.rs`). It must never publish into, invalidate or request anything from a `TreeService`: repairing the cache would hide the gaps it reports. This is the only place that walks the whole desktop at once.

### Every blocking call must release the GIL

In `crates/bromium/src/windriver.rs`, tree waits, sleeps and blocking COM calls are wrapped in `py.allow_threads(...)`. A blocking call made while holding the GIL freezes the caller's whole Python process. Preserve this whenever adding a method that can block. App launch and activation also run on the bounded worker in `deadline_worker.rs`, because an in-flight COM call cannot be cancelled.

### COM call cost dominates everything

Each property read on a `UIElement` is a cross-process RPC. When touching the walker, batch property reads, avoid cloning COM smart pointers, and don't add per-element allocations. `bromium_docs_for_agents/done/PERF_UITREE_REPORT.md` documents the hot paths measured before the incremental redesign (findings `P-01`…`P-08`); its code references may be outdated.

## Conventions

- Shared third-party crates go in the root `[workspace.dependencies]` and are referenced as `foo.workspace = true`. Add new Win32 APIs by extending the `windows` feature list there, not by adding a second `windows` dependency.
- `bromium`, `bromium-common` and `screen-capture` set `#![deny(unsafe_op_in_unsafe_fn)]` — keep explicit `unsafe {}` blocks inside `unsafe fn`.
- Python-facing errors map to the custom exceptions in `crates/bromium/src/exceptions.rs`: `ElementNotFoundError`, `AutomationError`, `TreeConstructionError` (startup membership or point-locator generation failed) and `StaleTreeError`; the last two subclass `TimeoutError`. Raise them through `logged_err` (or `stale_error` for a `StaleTree`) so they are logged. Invalid XPath raises `ValueError`. Don't leak `PyRuntimeError` from `WinDriver`/`Element` methods.
- `crates/bromium/bromium.pyi` is the hand-maintained type stub and `README.md` the hand-maintained API reference — both must be updated when the PyO3 surface changes.
- Code comments reference audit finding IDs (`F-05`, `R-P04`, `CF-28`); those trace back to the reports in `bromium_docs_for_agents/done/`. Keep the reference when editing such a line.
- `uitree` keeps deprecated aliases (`UITreeXML`, `SaveUIElementXML`, `UIElementInTreeXML`) pointing at the unified types; prefer the canonical names in new code.
