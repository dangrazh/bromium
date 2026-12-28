//! `bromium.scan_desktop()`: writes a full desktop snapshot, and how the live
//! tree of every driver in this process differs from it, to the log directory.
use crate::{exceptions::AutomationError, logging};
use pyo3::{exceptions::PyOSError, prelude::*};
use std::{
    fs::OpenOptions,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use uitree::{Absence, CacheState, Reconciliation, TreeService, WeakTreeService};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// A driver's live tree, which this registry does not keep alive.
struct Registered {
    number: u64,
    created: String,
    window_title: Option<String>,
    service: WeakTreeService,
}
static DRIVERS: Mutex<Vec<Registered>> = Mutex::new(Vec::new());

/// Makes a driver's live tree known to `scan_desktop`.
pub(crate) fn register(service: &TreeService, window_title: Option<&str>) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut drivers = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    drivers.retain(|d| d.service.upgrade().is_some());
    drivers.push(Registered {
        number: NEXT.fetch_add(1, Ordering::Relaxed),
        created: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        window_title: window_title.map(str::to_owned),
        service: service.downgrade(),
    });
}

struct LiveTree {
    label: String,
    service: TreeService,
    before: CacheState,
}
fn live_trees() -> Vec<LiveTree> {
    let drivers = DRIVERS.lock().unwrap_or_else(|e| e.into_inner());
    drivers
        .iter()
        .filter_map(|d| {
            let service = d.service.upgrade()?;
            Some(LiveTree {
                label: format!(
                    "WinDriver {} (created {}, window_title={:?})",
                    d.number, d.created, d.window_title
                ),
                before: service.cache_state(),
                service,
            })
        })
        .collect()
}

/// Result of `scan_desktop`: the files written, and their key figures.
#[pyclass(frozen, get_all)]
#[derive(Debug, Clone)]
pub struct DesktopScan {
    /// Full path of the desktop snapshot.
    snapshot_file: String,
    /// Full path of the comparison with the live tree of each driver.
    reconciliation_file: String,
    /// Elements in the snapshot.
    element_count: usize,
    /// False if some elements could not be read, or not before the timeout.
    complete: bool,
    /// Live trees compared; 0 if there is no WinDriver.
    driver_count: usize,
    /// Snapshot elements absent from a live tree for any reason, over all drivers.
    not_cached_count: usize,
    /// Those absent although the live tree counts as complete and up to date there.
    missing_count: usize,
}
#[pymethods]
impl DesktopScan {
    fn __repr__(&self) -> String {
        format!(
            "<DesktopScan element_count={} complete={} driver_count={} not_cached_count={} missing_count={} snapshot_file={:?} reconciliation_file={:?}>",
            self.element_count,
            if self.complete { "True" } else { "False" },
            self.driver_count,
            self.not_cached_count,
            self.missing_count,
            self.snapshot_file,
            self.reconciliation_file
        )
    }
}

/// Read every element on the desktop and write two files to the log directory:
/// the complete UI tree, and the elements each driver's live tree does not have.
///
/// Parameters:
///     timeout_ms (int | None): Time limit for reading the desktop. Defaults to
///         120000. What was read until then is written, with complete=False.
#[pyfunction]
#[pyo3(signature = (timeout_ms=None))]
pub fn scan_desktop(py: Python<'_>, timeout_ms: Option<u64>) -> PyResult<DesktopScan> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
    py.allow_threads(|| run(timeout))
}

fn run(timeout: Duration) -> PyResult<DesktopScan> {
    let directory = logging::log_directory()?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("timeout_ms is too large"))?;
    let trees = live_trees();
    let started = chrono::Local::now();
    let scan = uitree::scan_desktop(deadline)
        .map_err(|e| AutomationError::logged_err(format!("Desktop scan failed: {e}")))?;

    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let stamp = format!(
        "{}_{}_{}",
        started.format("%Y%m%d_%H%M%S"),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let incomplete = scan.incomplete_count();
    let header = |out: &mut dyn Write, title: &str| {
        writeln!(out, "{title}")?;
        writeln!(out, "bromium {}", env!("CARGO_PKG_VERSION"))?;
        writeln!(out, "Started:  {}", started.format("%Y-%m-%d %H:%M:%S%.3f"))?;
        writeln!(out, "Duration: {:.1} s", scan.elapsed.as_secs_f32())?;
        writeln!(
            out,
            "Desktop:  {} elements in {} top-level windows",
            scan.element_count(),
            scan.window_count()
        )?;
        if incomplete > 0 {
            writeln!(
                out,
                "INCOMPLETE: {incomplete} elements could not be read completely; search the snapshot for \"[INCOMPLETE\""
            )?;
        }
        writeln!(out)
    };

    // The snapshot first: it must survive whatever happens to the comparison.
    let snapshot_file = directory.join(format!("bromium_desktop_{stamp}.txt"));
    write_file(&snapshot_file, |out| {
        header(out, "Desktop snapshot")?;
        scan.write_tree(out)
    })?;
    let results: Vec<(&str, Reconciliation)> = trees
        .iter()
        .map(|t| {
            let result = uitree::reconcile(&scan, &t.before, &t.service);
            (t.label.as_str(), result)
        })
        .collect();
    let reconciliation_file = directory.join(format!("bromium_reconciliation_{stamp}.txt"));
    write_file(&reconciliation_file, |out| {
        header(out, "Desktop elements that are not in Bromium's live tree")?;
        writeln!(out, "Snapshot: {}", snapshot_file.display())?;
        if results.is_empty() {
            writeln!(
                out,
                "\nThere is no WinDriver, so there is no live tree to compare."
            )?;
        }
        for (label, result) in &results {
            writeln!(out, "\n=== {label} ===")?;
            result.write_report(&scan, out)?;
        }
        Ok(())
    })?;

    let result = DesktopScan {
        snapshot_file: snapshot_file.display().to_string(),
        reconciliation_file: reconciliation_file.display().to_string(),
        element_count: scan.element_count(),
        complete: incomplete == 0,
        driver_count: results.len(),
        not_cached_count: results.iter().map(|(_, r)| r.absent_count()).sum(),
        missing_count: results.iter().map(|(_, r)| r.count(Absence::Missing)).sum(),
    };
    log::info!("scan_desktop {}", result.__repr__());
    Ok(result)
}

fn write_file(
    path: &Path,
    content: impl FnOnce(&mut BufWriter<std::fs::File>) -> io::Result<()>,
) -> PyResult<()> {
    let write = || {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut out = BufWriter::new(file);
        content(&mut out)?;
        out.flush()
    };
    write().map_err(|e| PyOSError::new_err(format!("Failed to write '{}': {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_does_not_keep_a_driver_alive() {
        let service = TreeService::from_tree(uitree::UITree::empty());
        register(&service, Some("registry test"));
        let listed = || {
            live_trees()
                .iter()
                .any(|t| t.label.contains("registry test"))
        };
        assert!(listed());
        drop(service);
        assert!(!listed());
    }
}
