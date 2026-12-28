//! Shared incremental controller. One capture worker, bounded dirty regions,
//! short publication locks, and deadline-bound readers.
use crate::{
    CacheState, UITree,
    capture::{Capture, CaptureKind, CaptureRequest, ObservedScope, UiaCapture},
    event_scope::{self, NativeSource},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use uiautomation::types::StructureChangeType;
use windows::Win32::UI::Accessibility::IUIAutomationElement;

#[derive(Clone, Debug, thiserror::Error)]
#[error(
    "Tree coverage is stale ({reason}); scope={scope:?}, revision={revision}, coverage={coverage}"
)]
pub struct StaleTree {
    pub reason: String,
    pub scope: Option<String>,
    pub revision: u64,
    pub coverage: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PointPublishError {
    #[error("Point window invalidated during narrow capture")]
    Invalidated,
    #[error("{0}")]
    Other(String),
}
impl From<String> for PointPublishError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}
impl From<&str> for PointPublishError {
    fn from(value: &str) -> Self {
        Self::Other(value.into())
    }
}

#[derive(Clone, Debug)]
struct Dirty {
    kind: CaptureKind,
    /// Requested again after its capture started; not satisfied by that capture.
    again: Option<CaptureKind>,
    epoch: u64,
    retry_at: Instant,
    queued_at: Instant,
    error: Option<String>,
    /// Consecutive failures, and when the last one ended.
    failures: u32,
    failed_at: Option<Instant>,
}
impl Dirty {
    fn fail(&mut self, error: String, waited_for: bool) {
        let now = Instant::now();
        self.error = Some(error);
        self.failures = self.failures.saturating_add(1);
        self.failed_at = Some(now);
        self.retry_at = now + retry_delay(self.failures, waited_for);
    }
    /// Bring a backed-off retry forward to `delay` after the last failure.
    /// Never postpones, and leaves regions that have not failed alone.
    fn expedite(&mut self, delay: Duration) {
        if let Some(failed_at) = self.failed_at {
            self.retry_at = self.retry_at.min(failed_at + delay);
        }
    }
}
const FIRST_RETRY: Duration = Duration::from_secs(1);
/// Longest delay while a query or an expanded GUI branch needs the region.
const MAX_WAITED_RETRY: Duration = Duration::from_secs(5);
/// Longest delay for a region nobody is asking for.
const MAX_BACKGROUND_RETRY: Duration = Duration::from_secs(60);
fn retry_delay(failures: u32, waited_for: bool) -> Duration {
    let limit = if waited_for {
        MAX_WAITED_RETRY
    } else {
        MAX_BACKGROUND_RETRY
    };
    let doublings = failures.saturating_sub(1).min(16);
    (FIRST_RETRY * (1 << doublings)).min(limit)
}
struct State {
    /// Replaced, never modified: readers and builders keep using their version.
    tree: Arc<UITree>,
    dirty: HashMap<usize, Dirty>,
    epoch: u64,
    membership_at: Instant,
    invalidated_at: HashMap<crate::ElementIdentity, (u64, CaptureKind)>,
    invalidation_floor: u64,
    capture_timeout: Duration,
    interest: HashMap<usize, Instant>,
    discovery_epoch: u64,
    point_publications: HashMap<usize, u64>,
    excluded_process: Option<u32>,
    /// Target of the capture in progress, whose result events may contradict.
    capturing: Option<usize>,
    /// Changes to elements that are not cached, but that the capture in progress
    /// may be reading right now. Applied once it is published.
    uncached: Vec<(Vec<i32>, Change)>,
}
#[derive(Clone, Copy, Debug)]
enum Change {
    Region(CaptureKind),
    Structure(StructureChangeType),
}
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    stop: AtomicBool,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Clones share one controller and one committed tree; no copied cancellation state.
#[derive(Clone)]
pub struct TreeService {
    shared: Arc<Shared>,
    _lifetime: Arc<Lifetime>,
}
/// Refers to a controller without keeping it running.
#[derive(Clone)]
pub struct WeakTreeService {
    shared: Weak<Shared>,
    lifetime: Weak<Lifetime>,
}
impl WeakTreeService {
    pub fn upgrade(&self) -> Option<TreeService> {
        Some(TreeService {
            shared: self.shared.upgrade()?,
            _lifetime: self.lifetime.upgrade()?,
        })
    }
}
struct Lifetime(Arc<Shared>);
impl Drop for Lifetime {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.changed.notify_all();
    }
}
impl std::fmt::Debug for TreeService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeService")
            .field("revision", &self.snapshot().revision())
            .finish()
    }
}

impl TreeService {
    pub fn new() -> Self {
        Self::from_tree(UITree::empty())
    }
    pub fn from_tree(tree: UITree) -> Self {
        let service = Self::with_capture(tree, UiaCapture::default);
        start_events(Arc::clone(&service.shared), None);
        service
    }
    /// An independent desktop view excluding one process before capture and subscription.
    /// Intended for inspectors which must not recursively inspect their own accessibility UI.
    /// The default service (including Python callers) remains unfiltered.
    pub fn excluding_process(process: u32) -> Self {
        let service = Self::with_capture(UITree::empty(), move || {
            UiaCapture::excluding_process(process)
        });
        service.shared.state.lock().unwrap().excluded_process = Some(process);
        start_events(Arc::clone(&service.shared), Some(process));
        service
    }
    pub(crate) fn with_capture<C: Capture + 'static>(
        tree: UITree,
        factory: impl FnOnce() -> C + Send + 'static,
    ) -> Self {
        let initialized = tree.is_initialized();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                tree: Arc::new(tree),
                dirty: HashMap::new(),
                epoch: 0,
                invalidated_at: HashMap::new(),
                invalidation_floor: 0,
                membership_at: Instant::now(),
                capture_timeout: Duration::from_secs(120),
                interest: HashMap::new(),
                discovery_epoch: 0,
                point_publications: HashMap::new(),
                excluded_process: None,
                capturing: None,
                uncached: Vec::new(),
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            waker: Mutex::new(None),
        });
        if !initialized {
            mark(&mut shared.state.lock().unwrap(), 0, CaptureKind::Children);
        }
        let worker = Arc::clone(&shared);
        thread::spawn(move || run(worker, factory()));
        Self {
            _lifetime: Arc::new(Lifetime(Arc::clone(&shared))),
            shared,
        }
    }
    pub fn downgrade(&self) -> WeakTreeService {
        WeakTreeService {
            shared: Arc::downgrade(&self.shared),
            lifetime: Arc::downgrade(&self._lifetime),
        }
    }
    /// The committed tree and what is known to be outdated in it, as of one moment.
    pub fn cache_state(&self) -> CacheState {
        let s = self.shared.state.lock().unwrap();
        CacheState {
            tree: Arc::clone(&s.tree),
            outdated: s
                .dirty
                .iter()
                .map(|(&index, d)| {
                    let failure = d.error.clone().map(|error| (d.failures, error));
                    (index, (d.kind, failure))
                })
                .collect(),
        }
    }
    pub fn snapshot(&self) -> UITree {
        Arc::unwrap_or_clone(self.tree())
    }
    /// The committed tree. Copying or searching it does not need the lock.
    fn tree(&self) -> Arc<UITree> {
        Arc::clone(&self.shared.state.lock().unwrap().tree)
    }
    pub(crate) fn point_capture_context(&self) -> (u64, Option<u32>) {
        let s = self.shared.state.lock().unwrap();
        (s.epoch, s.excluded_process)
    }
    /// The unique cached node for a native window handle, without cloning the tree.
    pub(crate) fn region_for_handle(&self, handle: isize) -> Option<usize> {
        crate::point::cached_region(&self.tree(), handle)
    }
    pub(crate) fn point_host_hints(&self, x: i32, y: i32) -> Vec<Vec<crate::ElementIdentity>> {
        crate::point::cached_host_hints(&self.tree(), x, y)
    }

    /// Publish a positive point observation without certifying unrelated dirty
    /// descendants. It runs independently of a blocked background subtree capture.
    #[cfg(test)]
    pub(crate) fn publish_point(
        &self,
        desktop: &crate::ElementIdentity,
        observation: crate::Observation,
        target: &crate::ElementIdentity,
        process: u32,
        started_epoch: u64,
        deadline: Instant,
    ) -> Result<(UITree, usize), PointPublishError> {
        self.publish_point_partial(
            desktop,
            observation,
            target,
            process,
            started_epoch,
            deadline,
            &[],
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_point_partial(
        &self,
        desktop: &crate::ElementIdentity,
        observation: crate::Observation,
        target: &crate::ElementIdentity,
        process: u32,
        started_epoch: u64,
        deadline: Instant,
        partial_parents: &[crate::ElementIdentity],
        compared_snapshot: bool,
    ) -> Result<(UITree, usize), PointPublishError> {
        fn ancestry(
            node: &crate::Observation,
            target: &crate::ElementIdentity,
            path: &mut Vec<crate::ElementIdentity>,
        ) -> bool {
            path.push(node.properties.identity());
            if &node.properties.identity() == target {
                return true;
            }
            if node
                .children
                .iter()
                .flatten()
                .any(|child| ancestry(child, target, path))
            {
                return true;
            }
            path.pop();
            false
        }
        let mut path = Vec::new();
        let contains_target = ancestry(&observation, target, &mut path);
        let identity = observation.properties.identity();
        // Whether the observation still applies; the cached window if there is one.
        let check = |s: &State| -> Result<Option<usize>, PointPublishError> {
            if Instant::now() >= deadline {
                return Err("Point capture deadline expired".into());
            }
            if !s.tree.is_initialized() || s.tree.node(0).1.identity() != *desktop {
                return Err("Point capture desktop changed".into());
            }
            if s.excluded_process == Some(process) {
                return Err("Point capture process excluded".into());
            }
            let existing = s.tree.index_for_identity(&identity);
            if existing.is_none()
                && s.tree
                    .indices_for_id(&identity.runtime_id)
                    .iter()
                    .any(|&id| {
                        let cached = s.tree.node(id).1.identity();
                        cached.handle == identity.handle && !cached.is_resolvable()
                    })
            {
                return Err("Point window has ambiguous cached provider identity".into());
            }
            if existing.is_some_and(|id| s.tree.owning_window(id) != id) {
                return Err("Point window ancestry conflicts with cached ancestry".into());
            }
            if !contains_target {
                return Err("Point observation does not contain target".into());
            }
            // Events observed after acquisition started invalidate overlapping evidence.
            // Older dirtiness remains queued; unrelated windows cannot block this hit.
            let overlap = s
                .invalidated_at
                .iter()
                .find(|(identity, (epoch, _))| *epoch > started_epoch && path.contains(identity));
            if started_epoch < s.invalidation_floor || overlap.is_some() {
                log::debug!(
                    "point_invalidation target={target:?} started_epoch={started_epoch} current_epoch={} invalidation_floor={} overlap={overlap:?}",
                    s.epoch,
                    s.invalidation_floor
                );
                return Err(PointPublishError::Invalidated);
            }
            Ok(existing)
        };
        let build = |base: &UITree, existing: Option<usize>| {
            let (window, mut candidate) = match existing {
                Some(id) => (id, base.with_commit(id, observation.clone())?),
                None => {
                    let mut candidate = base.clone();
                    let id = candidate.discover_window(observation.properties.clone())?;
                    (id, candidate.with_commit(id, observation.clone())?)
                }
            };
            candidate.mark_partial_membership(partial_parents)?;
            let index = candidate
                .index_for_identity(target)
                .filter(|&id| candidate.is_descendant(id, window))
                .ok_or("Point target is missing or ambiguous in the captured ancestry")?;
            if !candidate.node(index).1.identity().is_resolvable()
                && !(compared_snapshot
                    && target.runtime_id.is_empty()
                    && target.occurrence.is_some())
            {
                return Err("Point target has snapshot-only identity".to_owned());
            }
            Ok((candidate, window, index))
        };
        // The checks run again under the lock that publishes the result.
        let (mut s, (candidate, window, index), elapsed) =
            build_unlocked(&self.shared, check, build)?;
        let candidate = Arc::new(candidate);
        let replaced = std::mem::replace(&mut s.tree, Arc::clone(&candidate));
        s.discovery_epoch += 1;
        let publication = s.discovery_epoch;
        s.point_publications.insert(window, publication);
        // Do not clear any dirty region: only the spine was acquired.
        let restricted = s
            .dirty
            .keys()
            .any(|&id| id == 0 || candidate.is_descendant(id, window));
        let retained = s.dirty.len();
        self.shared.changed.notify_all();
        drop(s);
        drop(replaced);
        if let Some(wake) = self.shared.waker.lock().unwrap().clone() {
            wake();
        }
        let mut result = Arc::unwrap_or_clone(candidate);
        if restricted || !result.has_complete_subtree(window) {
            result.restrict_point_locator(index);
        }
        result.log_commit(elapsed);
        log::debug!(
            "point_lookup published_spine window={} target={} revision={} retained_dirty_regions={}",
            window,
            index,
            result.revision(),
            retained
        );
        Ok((result, index))
    }
    pub fn revision(&self) -> u64 {
        self.shared.state.lock().unwrap().tree.revision()
    }
    pub fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        *self.shared.waker.lock().unwrap() = Some(Arc::new(wake));
    }
    pub fn cached_count(&self, title: Option<&str>) -> usize {
        let tree = self.tree();
        let roots = windows(&tree, title);
        tree.get_elements()
            .iter()
            .filter(|e| {
                e.get_tree_index() == 0
                    || roots
                        .iter()
                        .any(|&r| tree.is_descendant(e.get_tree_index(), r))
            })
            .count()
    }
    pub fn resolve_live(&self, id: &[i32]) -> Result<uiautomation::UIElement, String> {
        self.resolve_live_expected(id, None)
    }
    pub fn resolve_live_expected(
        &self,
        id: &[i32],
        expected: Option<usize>,
    ) -> Result<uiautomation::UIElement, String> {
        let (request, index) = self.live_request(id, expected)?;
        let live = crate::capture::resolve_live(&request)?;
        if self
            .shared
            .state
            .lock()
            .unwrap()
            .tree
            .try_node(index)
            .is_none_or(|(_, p)| {
                Some(p.identity()) != request.target.as_ref().map(|p| p.identity())
            })
        {
            return Err("Cached element changed during live resolution".into());
        }
        Ok(live)
    }
    fn live_request(
        &self,
        id: &[i32],
        expected: Option<usize>,
    ) -> Result<(CaptureRequest, usize), String> {
        let result = {
            let s = self.shared.state.lock().unwrap();
            let index = match expected {
                Some(token)
                    if s.tree
                        .try_node(token)
                        .is_some_and(|(_, p)| p.get_runtime_id() == id) =>
                {
                    token
                }
                Some(_) => return Err("Cached element was removed or replaced".into()),
                None => s
                    .tree
                    .index_for_id(id)
                    .ok_or("Element no longer cached or runtime ID is ambiguous")?,
            };
            if !s.tree.node(index).1.identity().is_resolvable() {
                return Err("Element has missing or ambiguous provider identity; snapshot-only occurrence cannot be used for actions".into());
            }
            (request(&s, index, CaptureKind::Properties), index)
        };
        Ok(result)
    }
    pub fn invalidate_action(&self, id: &[i32]) {
        let mut s = self.shared.state.lock().unwrap();
        for index in s.tree.indices_for_id(id) {
            let parent = s.tree.get_tree().node(index).parent;
            mark(
                &mut s,
                if parent == 0 { index } else { parent },
                CaptureKind::Subtree,
            );
            self.shared.changed.notify_all();
        }
    }
    pub fn cached_view(&self, title: Option<&str>) -> UITree {
        self.tree().view(title)
    }
    /// Reconcile possible removal after an action such as Close. For top-level
    /// windows this is shallow desktop membership, never desktop descendants.
    pub fn invalidate_parent_membership(&self, id: &[i32]) {
        let mut s = self.shared.state.lock().unwrap();
        for index in s.tree.indices_for_id(id) {
            let parent = s.tree.get_tree().node(index).parent;
            mark(&mut s, parent, CaptureKind::Children);
            self.shared.changed.notify_all();
        }
    }
    pub fn set_capture_timeout(&self, timeout: Duration) {
        self.shared.state.lock().unwrap().capture_timeout = timeout;
    }
    pub fn status(&self) -> String {
        let s = self.shared.state.lock().unwrap();
        format!(
            "revision={} dirty={} unobserved={} incomplete={}{}",
            s.tree.revision(),
            s.dirty.len(),
            s.tree
                .get_elements()
                .iter()
                .filter(|e| !s
                    .tree
                    .coverage(e.get_tree_index())
                    .is_some_and(|c| c.children_observed))
                .count(),
            s.tree.partial_count(),
            {
                let errors = region_errors(&s, |_, _| true);
                if errors.is_empty() {
                    String::new()
                } else {
                    format!(" error={}", errors.join("; "))
                }
            }
        )
    }
    pub fn invalidate(&self, index: usize, kind: CaptureKind) {
        let mut s = self.shared.state.lock().unwrap();
        if s.tree.get_tree().has_node(index) {
            mark(&mut s, index, kind);
        }
        self.shared.changed.notify_all();
    }
    pub fn invalidate_all(&self) {
        let mut s = self.shared.state.lock().unwrap();
        mark(&mut s, 0, CaptureKind::Children);
        for window in s.tree.children(0).to_vec() {
            mark(&mut s, window, CaptureKind::Subtree);
        }
        self.shared.changed.notify_all();
    }
    /// Nonblocking, explicit refresh of a region. Root requests reconcile membership only.
    /// Retries failed captures immediately, so do not call it per frame.
    pub fn request_region(&self, index: usize) {
        self.request_capture(
            index,
            if index == 0 {
                CaptureKind::Children
            } else {
                CaptureKind::Subtree
            },
            retry_now,
        );
    }
    /// Nonblocking, shallow expansion of a GUI branch. Unknown grandchildren remain lazy.
    /// Repeated per frame while the branch is open, so it only limits the backoff.
    pub fn request_children(&self, index: usize) {
        self.request_capture(index, CaptureKind::Children, |s, index| {
            for (_, d) in related_dirty(s, index) {
                d.expedite(MAX_WAITED_RETRY);
            }
        });
    }
    fn request_capture(
        &self,
        index: usize,
        kind: CaptureKind,
        bypass_backoff: impl FnOnce(&mut State, usize),
    ) {
        let mut s = self.shared.state.lock().unwrap();
        if s.tree.get_tree().has_node(index) {
            if !s.dirty.contains_key(&index) {
                mark(&mut s, index, kind);
            }
            bypass_backoff(&mut s, index);
        }
        self.shared.changed.notify_all();
    }
    pub fn refresh(&self, title: Option<&str>, deadline: Instant) -> Result<UITree, StaleTree> {
        {
            let mut s = self.shared.state.lock().unwrap();
            mark(&mut s, 0, CaptureKind::Children);
            retry_now(&mut s, 0);
            for window in windows(&s.tree, title) {
                mark(&mut s, window, CaptureKind::Subtree);
                retry_now(&mut s, window);
            }
        }
        self.shared.changed.notify_all();
        self.ensure(title, deadline)
    }

    /// Explicitly requested, fresh full-desktop verification. Never substitutes
    /// a new occurrence when the original point target disappears during capture.
    pub fn verify_locator(
        &self,
        identity: &crate::ElementIdentity,
        deadline: Instant,
    ) -> Result<(UITree, usize), StaleTree> {
        if !identity.is_resolvable() {
            return Err(StaleTree {
                reason: "Snapshot-only locator target cannot be pinned across a full scan".into(),
                scope: None,
                revision: self.snapshot().revision(),
                coverage: "reusable locator verification".into(),
            });
        }
        let tree = self.refresh(None, deadline)?;
        let fail = |reason: String| StaleTree {
            reason,
            scope: None,
            revision: tree.revision(),
            coverage: "reusable locator verification".into(),
        };
        let index = tree.index_for_identity(identity).ok_or_else(|| {
            fail("Original locator target disappeared or changed during full scan".into())
        })?;
        let locator = tree
            .get_reusable_locator(index, false)
            .map_err(|e| fail(e.to_string()))?;
        let matches = tree.query(&locator.xpath).map_err(&fail)?;
        if !locator.snapshot_unique || matches.len() != 1 || matches[0].identity() != *identity {
            return Err(fail(
                "Reusable locator is not unique in the full desktop snapshot".into(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(fail("Locator verification deadline expired".into()));
        }
        Ok((tree, index))
    }
    /// Membership only: useful for launch discovery without overwriting descendant coverage.
    pub fn membership(&self, deadline: Instant) -> Result<UITree, StaleTree> {
        self.invalidate(0, CaptureKind::Children);
        self.wait_scope(None, deadline, false, None)
    }
    pub fn ensure(&self, title: Option<&str>, deadline: Instant) -> Result<UITree, StaleTree> {
        self.wait_scope(title, deadline, true, None)
    }
    pub fn ensure_region(&self, index: usize, deadline: Instant) -> Result<UITree, StaleTree> {
        self.wait_scope(None, deadline, true, Some(index))
    }
    /// Only provably downward absolute paths can narrow acquisition automatically.
    /// Other XPath expressions retain conservative declared-scope coverage.
    pub fn ensure_query(
        &self,
        xpath: &str,
        title: Option<&str>,
        deadline: Instant,
    ) -> Result<UITree, StaleTree> {
        if let Some(prefix) = absolute_window_prefix(xpath) {
            return self.wait_scopes(title, deadline, true, None, Some(&prefix));
        }
        self.ensure(title, deadline)
    }
    fn wait_scope(
        &self,
        title: Option<&str>,
        deadline: Instant,
        descendants: bool,
        focus: Option<usize>,
    ) -> Result<UITree, StaleTree> {
        self.wait_scopes(title, deadline, descendants, focus, None)
    }
    fn wait_scopes(
        &self,
        title: Option<&str>,
        deadline: Instant,
        descendants: bool,
        focus: Option<usize>,
        prefix: Option<&str>,
    ) -> Result<UITree, StaleTree> {
        let mut s = self.shared.state.lock().unwrap();
        // Age checks are bounded repair, not a full desktop capture.
        if s.membership_at.elapsed() >= Duration::from_secs(2) && !s.dirty.contains_key(&0) {
            mark(&mut s, 0, CaptureKind::Children);
        }
        if descendants {
            for window in query_roots(&s.tree, title, focus, prefix) {
                if s.tree
                    .coverage(window)
                    .and_then(|c| c.children_observed_at)
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
                    && !s.dirty.contains_key(&window)
                {
                    mark(&mut s, window, CaptureKind::Subtree);
                }
            }
        }
        let mut expedited = HashSet::new();
        loop {
            // Recompute dependencies and certify them under the same publication lock.
            let roots = query_roots(&s.tree, title, focus, prefix);
            if focus.is_some_and(|id| !s.tree.get_tree().has_node(id)) {
                return Err(StaleTree {
                    reason: "Target removed during query".into(),
                    scope: title.map(str::to_owned),
                    revision: s.tree.revision(),
                    coverage: "removed".into(),
                });
            }
            if descendants && s.tree.is_initialized() {
                let mut missing = Vec::new();
                for &root in &roots {
                    unobserved(&s.tree, root, &mut missing);
                }
                for node in missing {
                    if !s.dirty.contains_key(&node) {
                        mark(&mut s, node, CaptureKind::Subtree);
                    }
                }
            }
            let blocks = |tree: &UITree, id: usize, d: &Dirty| {
                id == 0
                    || tree.get_tree().node(id).parent == 0 && d.kind == CaptureKind::Properties
                    || descendants
                        && roots.iter().any(|&root| {
                            tree.is_descendant(id, root) || tree.is_descendant(root, id)
                        })
            };
            let blocking: Vec<_> = s
                .dirty
                .iter()
                .filter(|&(&id, d)| s.tree.get_tree().has_node(id) && blocks(&s.tree, id, d))
                .map(|(&id, _)| id)
                .collect();
            if s.tree.is_initialized() && blocking.is_empty() {
                let tree = Arc::clone(&s.tree);
                drop(s);
                return Ok(tree.view(title));
            }
            // A new query does not sit out a background backoff. Once per region:
            // failures during this wait back off again, up to MAX_WAITED_RETRY.
            for id in blocking {
                if expedited.insert(id)
                    && let Some(d) = s.dirty.get_mut(&id)
                {
                    d.expedite(FIRST_RETRY);
                }
            }
            for id in std::iter::once(0).chain(roots.iter().copied()) {
                s.interest
                    .entry(id)
                    .and_modify(|until| *until = (*until).max(deadline))
                    .or_insert(deadline);
            }
            self.shared.changed.notify_all();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StaleTree {
                    reason: {
                        let errors = region_errors(&s, |id, d| blocks(&s.tree, id, d));
                        if errors.is_empty() {
                            "query deadline expired".into()
                        } else {
                            format!("query deadline expired; {}", errors.join("; "))
                        }
                    },
                    scope: title.map(str::to_owned),
                    revision: s.tree.revision(),
                    coverage: "dirty or unobserved".into(),
                });
            }
            // Wake on publication/invalidation, not polling provider calls on the caller.
            s = self.shared.changed.wait_timeout(s, remaining).unwrap().0;
        }
    }
}
impl Default for TreeService {
    fn default() -> Self {
        Self::new()
    }
}

fn absolute_window_prefix(xpath: &str) -> Option<String> {
    if !xpath.starts_with('/') || xpath.starts_with("//") {
        return None;
    }
    let mut segments = Vec::new();
    // Deliberately small grammar; quoted slashes and complex predicates fall back.
    for segment in xpath[1..].split('/') {
        if segment.is_empty() {
            continue;
        }
        let (tag, predicate) = segment
            .split_once('[')
            .map_or((segment, None), |(a, b)| (a, Some(b)));
        if tag.is_empty()
            || !tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '*')
        {
            return None;
        }
        if let Some(predicate) = predicate {
            let body = predicate.strip_suffix(']')?;
            if !body.chars().all(|c| c.is_ascii_digit()) {
                let value = body
                    .strip_prefix("@Name=")
                    .or_else(|| body.strip_prefix("@AutomationId="))
                    .or_else(|| body.strip_prefix("@NodeKey="))?;
                let quote = value.chars().next()?;
                if quote != '\'' && quote != '"' {
                    return None;
                }
                let literal = value.strip_prefix(quote)?.strip_suffix(quote)?;
                if literal.contains(quote) || literal.contains(['[', ']']) {
                    return None;
                }
            }
        }
        segments.push(segment);
    }
    if segments.len() < 2 {
        return None;
    }
    // The first two edges must be child edges, not descendant shortcuts.
    let prefix = format!("/{}/{}", segments[0], segments[1]);
    xpath.starts_with(&prefix).then_some(prefix)
}

fn windows(tree: &UITree, title: Option<&str>) -> Vec<usize> {
    tree.children(0)
        .iter()
        .copied()
        .filter(|&i| title.is_none_or(|title| tree.node(i).1.get_name().contains(title)))
        .collect()
}
fn query_roots(
    tree: &UITree,
    title: Option<&str>,
    focus: Option<usize>,
    prefix: Option<&str>,
) -> Vec<usize> {
    if let Some(id) = focus {
        return vec![id];
    }
    let allowed = windows(tree, title);
    if let Some(prefix) = prefix {
        return tree
            .query(prefix)
            .unwrap_or_default()
            .iter()
            .filter_map(|p| tree.index_for_identity(&p.identity()))
            .filter(|id| allowed.contains(id))
            .collect();
    }
    allowed
}
fn unobserved(tree: &UITree, index: usize, output: &mut Vec<usize>) {
    if !tree.coverage(index).is_some_and(|c| {
        c.children_observed
            && c.observed_at.elapsed() < Duration::from_secs(30)
            && c.children_observed_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
    }) {
        output.push(index);
        return;
    }
    for &child in tree.children(index) {
        unobserved(tree, child, output);
    }
}
fn mark(s: &mut State, index: usize, kind: CaptureKind) {
    let mut index = index;
    let mut kind = kind;
    // Snapshot-only nodes have no safe live locator. Repair their nearest
    // resolvable parent, preserving ambiguity until a fresh observation replaces it.
    while index != 0
        && s.tree
            .try_node(index)
            .is_some_and(|(_, p)| !p.identity().is_resolvable())
    {
        index = s.tree.get_tree().node(index).parent;
        kind = match kind {
            CaptureKind::Properties | CaptureKind::Observed => CaptureKind::Observed,
            CaptureKind::Children | CaptureKind::Subtree => CaptureKind::Subtree,
        };
    }
    // Desktop-wide invalidation is always decomposed into shallow membership
    // plus window patches; never send a desktop Subtree request implicitly.
    let kind = if index == 0 {
        kind.min(CaptureKind::Children)
    } else {
        kind
    };
    s.epoch += 1;
    // Keep tombstones until bounded eviction: a background removal must not
    // erase evidence that a point capture was invalidated while it was running.
    if s.invalidated_at.len() >= 100_000 {
        s.invalidated_at.clear();
        s.invalidation_floor = s.epoch;
    }
    if let Some((_, properties)) = s.tree.try_node(index) {
        s.invalidated_at
            .insert(properties.identity(), (s.epoch, kind));
    }
    let tracked = event_scope::tracked(&s.tree, index);
    if let Some(ancestor) = s
        .dirty
        .iter()
        .find(|(id, d)| {
            // A capture in progress may have passed this element already.
            **id != index
                && Some(**id) != s.capturing
                && event_scope::covers(d.kind, kind, tracked)
                && s.tree.is_descendant(index, **id)
        })
        .map(|(&id, _)| id)
    {
        s.dirty.get_mut(&ancestor).unwrap().epoch = s.epoch;
        return;
    }
    if let Some(d) = s.dirty.get_mut(&index) {
        // Fixed coalescing window: later events cannot defer the first event forever
        // or defeat failure backoff. This is separate from coverage age.
        if s.capturing == Some(index) {
            d.again = Some(
                d.again
                    .map_or(kind, |again| event_scope::combine(again, kind, tracked)),
            );
        } else {
            d.kind = event_scope::combine(d.kind, kind, tracked);
        }
        d.epoch = s.epoch;
        return;
    }
    let queued_at = Instant::now();
    s.dirty.insert(
        index,
        Dirty {
            kind,
            again: None,
            epoch: s.epoch,
            retry_at: queued_at + Duration::from_millis(20),
            queued_at,
            error: None,
            failures: 0,
            failed_at: None,
        },
    );
}
/// Dirty regions that must be repaired before `scope` is usable: those inside it,
/// its ancestors and desktop membership. The desktop itself only depends on itself.
fn related_dirty(s: &mut State, scope: usize) -> impl Iterator<Item = (usize, &mut Dirty)> {
    let State { dirty, tree, .. } = s;
    dirty.iter_mut().filter_map(move |(&id, d)| {
        (id == 0 || scope != 0 && (tree.is_descendant(id, scope) || tree.is_descendant(scope, id)))
            .then_some((id, d))
    })
}
/// Explicit user request: forget earlier failures and retry without delay.
fn retry_now(s: &mut State, scope: usize) {
    for (_, d) in related_dirty(s, scope) {
        d.expedite(Duration::ZERO);
        d.failures = 0;
    }
}
/// Whether a query that is still waiting needs this region.
fn waited_for(s: &State, id: usize) -> bool {
    let now = Instant::now();
    s.interest.iter().any(|(&root, &until)| {
        until > now
            && (root == id
                || root != 0
                    && id != 0
                    && (s.tree.is_descendant(id, root) || s.tree.is_descendant(root, id)))
    })
}
/// A broken-off enumeration was published for what it did observe. Repeat only
/// that node, backing off like a failed repair. `failures` holds the counts from
/// before the commit cleared the repaired regions.
fn retry_truncated(s: &mut State, failures: &HashMap<usize, u32>) {
    for node in s.tree.truncated_nodes() {
        let queued = s.dirty.iter().any(|(&id, d)| {
            id == node
                || event_scope::covers(d.kind, CaptureKind::Children, true)
                    && s.tree.is_descendant(node, id)
        });
        if queued {
            continue;
        }
        mark(s, node, CaptureKind::Children);
        // `mark` moves snapshot-only nodes to their nearest resolvable ancestor.
        let mut index = node;
        while index != 0 && !s.dirty.contains_key(&index) {
            index = s.tree.get_tree().node(index).parent;
        }
        let waited_for = waited_for(s, index);
        if let Some(d) = s.dirty.get_mut(&index) {
            d.failures = failures.get(&index).copied().unwrap_or(0);
            d.fail(
                "capture: element became unavailable while listing its siblings".into(),
                waited_for,
            );
        }
    }
}
fn region_errors(s: &State, relevant: impl Fn(usize, &Dirty) -> bool) -> Vec<String> {
    let mut errors: Vec<_> = s
        .dirty
        .iter()
        .filter(|(id, d)| s.tree.get_tree().has_node(**id) && relevant(**id, d))
        .filter_map(|(&id, d)| d.error.as_ref().map(|error| (id, error)))
        .collect();
    errors.sort_by_key(|(id, _)| *id);
    errors
        .into_iter()
        .map(|(id, error)| format!("target={id}: {error}"))
        .collect()
}
fn request(s: &State, target: usize, kind: CaptureKind) -> CaptureRequest {
    let window = s.tree.owning_window(target);
    let mut path: Vec<_> = s
        .tree
        .get_tree()
        .get_path_to_element(target)
        .into_iter()
        .map(|i| s.tree.node(i).1.identity())
        .collect();
    // The arena path omits Desktop, which can anchor handle-less top-level nodes.
    if target != 0
        && s.tree.node(target).1.identity().native_anchor() == Some(&s.tree.node(0).1.identity())
    {
        path.insert(0, s.tree.node(0).1.identity());
    }
    CaptureRequest {
        target: s
            .tree
            .is_initialized()
            .then(|| s.tree.node(target).1.clone()),
        path,
        window_handle: s.tree.node(window).1.get_handle(),
        kind,
        observed: (kind == CaptureKind::Observed)
            .then(|| ObservedScope::of(&s.tree, target))
            .flatten(),
        deadline: Instant::now() + s.capture_timeout,
    }
}
fn run<C: Capture>(shared: Arc<Shared>, mut capture: C) {
    let mut jobs = 0_u64;
    while !shared.stop.load(Ordering::Acquire) {
        let job = {
            let mut s = shared.state.lock().unwrap();
            let valid: Vec<_> = s
                .dirty
                .keys()
                .copied()
                .filter(|&id| !s.tree.get_tree().has_node(id))
                .collect();
            for id in valid {
                s.dirty.remove(&id);
            }
            s.interest.retain(|_, until| *until > Instant::now());
            // Every fourth job uses FIFO, reserving capacity for background repair.
            let next = s
                .dirty
                .iter()
                .filter(|(_, d)| d.retry_at <= Instant::now())
                .min_by_key(|(i, d)| (jobs % 4 != 3 && !waited_for(&s, **i), d.epoch))
                .map(|(&id, d)| (id, d.clone()));
            s.capturing = next.as_ref().map(|(id, _)| *id);
            s.uncached.clear();
            match next {
                Some((id, dirty)) => Some((
                    id,
                    dirty.clone(),
                    request(&s, id, dirty.kind),
                    s.discovery_epoch,
                    s.epoch,
                )),
                None => {
                    let delay = s
                        .dirty
                        .values()
                        .map(|d| d.retry_at.saturating_duration_since(Instant::now()))
                        .min()
                        .unwrap_or(Duration::from_millis(100))
                        .min(Duration::from_millis(100));
                    drop(shared.changed.wait_timeout(s, delay).unwrap());
                    None
                }
            }
        };
        let Some((id, dirty, request, discovery_epoch, started_epoch)) = job else {
            continue;
        };
        jobs = jobs.wrapping_add(1);
        log::debug!(
            "tree_schedule target={} kind={:?} queue_wait_us={} window_handle={}",
            id,
            dirty.kind,
            dirty.queued_at.elapsed().as_micros(),
            request.window_handle
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            capture.capture(&request, &shared.stop)
        }))
        .unwrap_or_else(|_| Err("Capture worker panicked; coverage retained for retry".into()));
        let phase = if result.is_ok() { "commit" } else { "capture" };
        // Events keep counting as "during the capture" until its result is published.
        let published = build_unlocked(
            &shared,
            |s| {
                // A newer point observation of the same window wins.
                let superseded = discovery_epoch != s.discovery_epoch
                    && (id == 0
                        || s.point_publications.iter().any(|(&window, &epoch)| {
                            epoch > discovery_epoch
                                && (s.tree.is_descendant(id, window)
                                    || s.tree.is_descendant(window, id))
                        }));
                if superseded { Err(Superseded) } else { Ok(()) }
            },
            |base, ()| {
                Ok(result
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|observation| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            base.with_commit(id, observation.clone())
                        }))
                        .unwrap_or_else(|_| Err("Tree update panicked; tree unchanged".into()))
                    }))
            },
        );
        let Ok((mut s, result, elapsed)) = published else {
            let mut s = shared.state.lock().unwrap();
            s.capturing = None;
            fold_again(&mut s, id);
            log::debug!(
                "tree_capture_superseded target={} identity={:?} reason=point_discovery captured_epoch={} current_epoch={}",
                id,
                request.target.as_ref().map(|p| p.identity()),
                discovery_epoch,
                s.discovery_epoch
            );
            shared.changed.notify_all();
            continue;
        };
        s.capturing = None;
        // Large trees are released after the lock.
        let mut replaced = None;
        let result = result.map(|tree| {
            replaced = Some(std::mem::replace(&mut s.tree, Arc::new(tree)));
        });
        {
            let State {
                point_publications,
                tree,
                ..
            } = &mut *s;
            point_publications.retain(|&id, _| tree.get_tree().has_node(id));
        }
        match result {
            Ok(()) => {
                let failures = s
                    .dirty
                    .iter()
                    .filter(|(_, d)| d.failures > 0)
                    .map(|(&node, d)| (node, d.failures))
                    .collect();
                let covered: Vec<_> = s
                    .dirty
                    .iter()
                    .filter(|(node, d)| {
                        // Everything reported before the capture started.
                        d.epoch <= started_epoch
                            && (**node == id
                                || event_scope::covers(
                                    dirty.kind,
                                    d.kind,
                                    event_scope::tracked(&s.tree, **node),
                                ) && s.tree.is_descendant(**node, id))
                    })
                    .map(|(&node, _)| node)
                    .collect();
                for node in covered {
                    s.dirty.remove(&node);
                }
                if id == 0 {
                    s.membership_at = Instant::now();
                }
                // Changed again meanwhile: a new request, for that change only.
                if let Some(d) = s.dirty.remove(&id) {
                    mark(&mut s, id, d.again.unwrap_or(d.kind));
                }
                for (runtime_id, change) in std::mem::take(&mut s.uncached) {
                    mark_by_id(&mut s, &runtime_id, change);
                }
                retry_truncated(&mut s, &failures);
            }
            Err(error) => {
                log::debug!(
                    "tree_repair_failed phase={} target={} kind={:?} runtime_id={:?} name={:?} control_type={:?} window_handle={} revision={} error={:?}",
                    phase,
                    id,
                    request.kind,
                    request.target.as_ref().map(|p| p.get_runtime_id()),
                    request.target.as_ref().map(|p| p.get_name()),
                    request.target.as_ref().map(|p| p.get_control_type()),
                    request.window_handle,
                    s.tree.revision(),
                    error
                );
                fold_again(&mut s, id);
                let waited_for = waited_for(&s, id);
                if let Some(d) = s.dirty.get_mut(&id) {
                    d.fail(format!("{phase}: {error}"), waited_for);
                    log::debug!(
                        "tree_retry target={} failures={} delay_ms={} waited_for={}",
                        id,
                        d.failures,
                        retry_delay(d.failures, waited_for).as_millis(),
                        waited_for
                    );
                }
                // A vanished target needs its parent's membership checked, never a global subtree walk.
                if id != 0 && s.tree.get_tree().has_node(id) {
                    let parent = s.tree.get_tree().node(id).parent;
                    if !s.dirty.contains_key(&parent) {
                        mark(&mut s, parent, CaptureKind::Children);
                    }
                }
            }
        }
        shared.changed.notify_all();
        let committed = replaced.is_some().then(|| Arc::clone(&s.tree));
        drop(s);
        drop(replaced);
        if let Some(tree) = committed {
            tree.log_commit(elapsed);
        }
        if let Some(wake) = shared.waker.lock().unwrap().clone() {
            wake();
        }
    }
}
struct Superseded;
impl From<String> for Superseded {
    fn from(_: String) -> Self {
        unreachable!("the worker's build reports failures in its result")
    }
}
/// Attempts to build a new tree without the lock before building under it, so
/// that frequent publications by others cannot postpone this one forever.
const UNLOCKED_ATTEMPTS: usize = 2;
/// Builds something from the committed tree without blocking events and readers.
/// Returns it with the lock held and the tree it was built from still committed,
/// so the caller can publish it. `check` runs under the lock, last right before
/// returning; its error abandons the attempt.
fn build_unlocked<'a, C, T, E: From<String>>(
    shared: &'a Shared,
    check: impl Fn(&State) -> Result<C, E>,
    build: impl Fn(&UITree, C) -> Result<T, String>,
) -> Result<(MutexGuard<'a, State>, T, Duration), E> {
    let mut built: Option<(Arc<UITree>, Result<T, String>, Duration)> = None;
    for attempt in 0.. {
        let s = shared.state.lock().unwrap();
        let checked = check(&s)?;
        if let Some((_, result, elapsed)) = built.take_if(|(base, ..)| Arc::ptr_eq(base, &s.tree)) {
            return Ok((s, result?, elapsed));
        }
        let started = Instant::now();
        if attempt == UNLOCKED_ATTEMPTS {
            let result = build(&s.tree, checked)?;
            return Ok((s, result, started.elapsed()));
        }
        let base = Arc::clone(&s.tree);
        drop(s);
        let result = build(&base, checked);
        built = Some((base, result, started.elapsed()));
    }
    unreachable!()
}

/// Invalidate because of an event. Logs what first made a region stale.
fn mark_event(s: &mut State, cause: impl std::fmt::Debug, (index, kind): (usize, CaptureKind)) {
    if log::log_enabled!(log::Level::Debug) && !s.dirty.contains_key(&index) {
        log::debug!("tree_event cause={cause:?} target={index} kind={kind:?}");
    }
    mark(s, index, kind);
}
/// The capture did not succeed: its retry must satisfy later requests as well.
fn fold_again(s: &mut State, index: usize) {
    if !s.tree.get_tree().has_node(index) {
        return;
    }
    let tracked = event_scope::tracked(&s.tree, index);
    if let Some(d) = s.dirty.get_mut(&index)
        && let Some(again) = d.again.take()
    {
        d.kind = event_scope::combine(d.kind, again, tracked);
    }
}
/// Invalidate every cached occurrence of a runtime ID. False if there is none.
fn mark_by_id(s: &mut State, runtime_id: &[i32], change: Change) -> bool {
    let targets = s.tree.indices_for_id(runtime_id);
    for &target in &targets {
        match change {
            Change::Region(kind) => mark_event(s, change, (target, kind)),
            Change::Structure(kind) => {
                let region = event_scope::structure_change(&s.tree, target, kind);
                mark_event(s, change, region);
            }
        }
    }
    !targets.is_empty()
}
/// An event about one element below `owner`. If it is not cached there is nothing
/// to correct, unless a capture in progress is reading it: then decide afterwards.
fn mark_element(s: &mut State, owner: usize, runtime_id: Vec<i32>, change: Change) -> bool {
    if mark_by_id(s, &runtime_id, change) {
        return true;
    }
    if let Some(index) = s.capturing
        && s.tree.get_tree().has_node(index)
        && (s.tree.is_descendant(index, owner) || s.tree.is_descendant(owner, index))
    {
        if s.uncached.len() < MAX_UNCACHED {
            s.uncached.push((runtime_id, change));
        } else {
            mark(s, index, CaptureKind::Observed);
        }
    }
    false
}
const MAX_UNCACHED: usize = 1024;

/// Elements reported as added below a window but not cached yet. Their parent is
/// looked up on the event thread, since callbacks must not call the provider.
#[derive(Default)]
struct Arrivals {
    pending: Vec<Arrival>,
    /// Windows with more arrivals than are worth tracing individually.
    overflow: HashSet<usize>,
}
struct Arrival {
    owner: usize,
    runtime_id: Vec<i32>,
    element: windows::core::AgileReference<IUIAutomationElement>,
}
const MAX_ARRIVALS: usize = 64;
const ARRIVAL_BUDGET: Duration = Duration::from_millis(100);
impl Arrivals {
    fn push(&mut self, owner: usize, runtime_id: Vec<i32>, sender: &uiautomation::UIElement) {
        if self.overflow.contains(&owner) || self.pending.iter().any(|a| a.runtime_id == runtime_id)
        {
            return;
        }
        let element: &IUIAutomationElement = sender.as_ref();
        match windows::core::AgileReference::new(element) {
            Ok(element) if self.pending.len() < MAX_ARRIVALS => self.pending.push(Arrival {
                owner,
                runtime_id,
                element,
            }),
            _ => {
                self.overflow.insert(owner);
            }
        }
    }
}
/// The nearest cached ancestor of an added element, and the IDs of uncached
/// ancestors in between. None if the element is gone again; Err if it cannot be placed.
fn cached_parent(
    shared: &Shared,
    walker: &uiautomation::UITreeWalker,
    arrival: &Arrival,
) -> Result<Option<(usize, Vec<Vec<i32>>)>, String> {
    let mut uncached = Vec::new();
    let gone = |e: &uiautomation::Error| {
        e.code() == windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE as i32
    };
    let mut element =
        uiautomation::UIElement::from(arrival.element.resolve().map_err(|e| e.to_string())?);
    for _ in 0..32 {
        let parent = walker.get_parent(&element).and_then(|parent| {
            let id = parent.get_runtime_id()?;
            let handle: isize = parent.get_native_window_handle()?.into();
            Ok((parent, id, handle))
        });
        let (parent, id, handle) = match parent {
            Ok(parent) => parent,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let s = shared.state.lock().unwrap();
        let mut matches = s
            .tree
            .indices_for_id(&id)
            .into_iter()
            .filter(|&index| s.tree.node(index).1.get_handle() == handle);
        match (matches.next(), matches.next()) {
            (Some(index), None) => return Ok(Some((index, uncached))),
            (Some(_), Some(_)) => return Err("ambiguous parent".into()),
            _ => {
                uncached.push(id);
                element = parent;
            }
        }
    }
    Err("no cached ancestor".into())
}
fn place_arrivals(
    shared: &Shared,
    walker: Option<&uiautomation::UITreeWalker>,
    arrivals: &Mutex<Arrivals>,
) {
    let Arrivals {
        pending,
        mut overflow,
    } = std::mem::take(&mut *arrivals.lock().unwrap());
    if pending.is_empty() && overflow.is_empty() {
        return;
    }
    let started = Instant::now();
    for arrival in pending {
        // An overflowing window is refreshed as a whole anyway.
        if overflow.contains(&arrival.owner) {
            continue;
        }
        let parent = match walker {
            Some(walker) if started.elapsed() < ARRIVAL_BUDGET => {
                cached_parent(shared, walker, &arrival)
            }
            _ => Err("no time to look up the parent".into()),
        };
        let mut s = shared.state.lock().unwrap();
        match parent {
            Ok(Some((index, uncached))) if s.tree.get_tree().has_node(index) => {
                // A capture in progress may add these with their older child lists.
                for id in uncached {
                    let change = Change::Structure(StructureChangeType::ChildrenBulkAdded);
                    mark_element(&mut s, arrival.owner, id, change);
                }
                let region = event_scope::membership(&s.tree, index);
                mark_event(&mut s, "ChildAdded", region);
            }
            // Gone again, or its ancestor is; the removal raises its own event.
            Ok(_) => {}
            Err(reason) => {
                log::debug!("tree_event_unplaced owner={} {reason}", arrival.owner);
                overflow.insert(arrival.owner);
            }
        }
    }
    let mut s = shared.state.lock().unwrap();
    for owner in overflow {
        if s.tree.get_tree().has_node(owner) {
            mark_event(&mut s, "ChildAdded", (owner, CaptureKind::Observed));
        }
    }
    drop(s);
    shared.changed.notify_all();
}

/// The cached node closest to a window. A destroyed window has no ancestors left,
/// but may still be cached itself.
fn native_source(
    handles: &HashMap<isize, usize>,
    hwnd: windows::Win32::Foundation::HWND,
) -> NativeSource {
    use windows::Win32::UI::WindowsAndMessaging::{GA_PARENT, GetAncestor};
    if let Some(&index) = handles.get(&(hwnd.0 as isize)) {
        return NativeSource::Cached(index);
    }
    let mut current = hwnd;
    for level in 0..64 {
        // SAFETY: read-only query; stale handles yield a null result.
        current = unsafe { GetAncestor(current, GA_PARENT) };
        if current.is_invalid() {
            break;
        }
        if let Some(&index) = handles.get(&(current.0 as isize)) {
            return if level == 0 {
                NativeSource::Parent(index)
            } else {
                NativeSource::Ancestor(index)
            };
        }
    }
    NativeSource::Unknown
}

/// Event callbacks must not synchronously call the live provider. Runtime identity
/// travels in the event's cache; unavailable identity falls back to its owner.
fn event_runtime_id(sender: &uiautomation::UIElement) -> Option<Vec<i32>> {
    use uiautomation::{types::UIProperty, variants::Value};
    match sender
        .get_cached_property_value(UIProperty::RuntimeId)
        .ok()?
        .get_value()
        .ok()?
    {
        Value::ArrayI4(id) => Some(id),
        _ => None,
    }
}

fn excluded_window(handle: isize, excluded_process: Option<u32>) -> bool {
    let Some(excluded) = excluded_process else {
        return false;
    };
    let mut process = 0;
    // Only queries the HWND owner; never calls the accessibility provider.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
            windows::Win32::Foundation::HWND(handle as *mut _),
            Some(&mut process),
        );
    }
    process != 0 && process == excluded
}

fn start_events(shared: Arc<Shared>, excluded_process: Option<u32>) {
    thread::spawn(move || {
        use uiautomation::{
            events::*,
            types::{TreeScope, UIProperty},
        };
        let mut monitor = winevent_monitor::WinEventMonitor::try_new().ok();
        let automation = bromium_common::get_ui_automation_instance().ok();
        let mut subscriptions = HashMap::new();
        let mut desktop_handler = None;
        let arrivals = Arc::new(Mutex::new(Arrivals::default()));
        let walker = automation
            .as_ref()
            .and_then(|a| a.get_control_view_walker().ok());
        if let Some(a) = &automation
            && let Ok(root) = a.get_root_element()
        {
            let state = Arc::clone(&shared);
            let handler: UIStructureChangeEventHandler = (Box::new(
                move |sender: &uiautomation::UIElement,
                      _: StructureChangeType,
                      _: Option<&[i32]>| {
                    // Cached properties only: callbacks must not reenter a live provider.
                    if let Some(process) = excluded_process
                        && matches!(sender.get_cached_property_value(UIProperty::ProcessId)
                            .ok().and_then(|v| v.get_value().ok()),
                            Some(uiautomation::variants::Value::I4(pid)) if pid == process as i32)
                    {
                        return Ok(());
                    }
                    mark(&mut state.state.lock().unwrap(), 0, CaptureKind::Children);
                    state.changed.notify_all();
                    Ok(())
                },
            )
                as Box<CustomStructureChangedEventHandlerFn>)
                .into();
            let desktop_cache = a
                .create_cache_request()
                .and_then(|cache| {
                    cache.set_tree_scope(TreeScope::Element)?;
                    cache.add_property(UIProperty::ProcessId)?;
                    Ok(cache)
                })
                .ok();
            if let Err(e) = a.add_structure_changed_event_handler(
                &root,
                TreeScope::Children,
                desktop_cache.as_ref(),
                &handler,
            ) {
                log::warn!("Desktop events unavailable: {e}");
            }
            desktop_handler = Some(handler);
            // Close the startup subscription/discovery race.
            mark(&mut shared.state.lock().unwrap(), 0, CaptureKind::Children);
            shared.changed.notify_all();
        }
        while !shared.stop.load(Ordering::Acquire) {
            let window_ids: Vec<_> = {
                let s = shared.state.lock().unwrap();
                s.tree
                    .children(0)
                    .iter()
                    .map(|&id| {
                        (
                            id,
                            s.tree.node(id).1.get_handle(),
                            s.tree.node(id).1.get_runtime_id().to_vec(),
                        )
                    })
                    .collect()
            };
            if let Some(a) = &automation {
                let removed: Vec<_> = subscriptions
                    .keys()
                    .copied()
                    .filter(|id| !window_ids.iter().any(|(live, _, _)| live == id))
                    .collect();
                for id in removed {
                    if let Some((element, property, structure)) = subscriptions.remove(&id) {
                        let _ = a.remove_property_changed_event_handler(&element, &property);
                        let _ = a.remove_structure_changed_event_handler(&element, &structure);
                    }
                }
                for (owner, handle, expected) in &window_ids {
                    if subscriptions.contains_key(owner)
                        || *handle == 0
                        || excluded_window(*handle, excluded_process)
                    {
                        continue;
                    }
                    let Ok(element) =
                        a.element_from_handle(uiautomation::types::Handle::from(*handle))
                    else {
                        continue;
                    };
                    if element.get_runtime_id().ok().as_ref() != Some(expected) {
                        continue;
                    }
                    let owner = *owner;
                    log::debug!("tree_subscribe target={} window_handle={}", owner, handle);
                    let state = Arc::clone(&shared);
                    let property = crate::event_handler::property_handler(
                        move |sender: &uiautomation::UIElement, property: UIProperty| {
                            let id = event_runtime_id(sender);
                            let mut s = state.state.lock().unwrap();
                            if !s.tree.get_tree().has_node(owner) {
                                return;
                            }
                            // Moving a container moves its contents, without further events.
                            let kind = if property == UIProperty::BoundingRectangle {
                                CaptureKind::Observed
                            } else {
                                CaptureKind::Properties
                            };
                            match id.filter(|id| !id.is_empty()) {
                                Some(id) => {
                                    mark_element(&mut s, owner, id, Change::Region(kind));
                                }
                                None => {
                                    mark_event(&mut s, property, (owner, CaptureKind::Observed));
                                }
                            }
                            state.changed.notify_all();
                        },
                    );
                    let state = Arc::clone(&shared);
                    let added = Arc::clone(&arrivals);
                    let structure: UIStructureChangeEventHandler = (Box::new(
                        move |sender: &uiautomation::UIElement,
                              kind: StructureChangeType,
                              _: Option<&[i32]>| {
                            let id = event_runtime_id(sender);
                            let mut s = state.state.lock().unwrap();
                            if !s.tree.get_tree().has_node(owner) {
                                return Ok(());
                            }
                            match id.filter(|id| !id.is_empty()) {
                                Some(id) => {
                                    let cached = mark_element(
                                        &mut s,
                                        owner,
                                        id.clone(),
                                        Change::Structure(kind),
                                    );
                                    // An unread window has no child list to correct.
                                    let reading = s.capturing.is_some_and(|index| {
                                        s.tree.is_descendant(index, owner)
                                            || s.tree.is_descendant(owner, index)
                                    });
                                    if !cached
                                        && kind == StructureChangeType::ChildAdded
                                        && (reading || event_scope::tracked(&s.tree, owner))
                                    {
                                        drop(s);
                                        added.lock().unwrap().push(owner, id, sender);
                                    }
                                }
                                None => mark_event(&mut s, kind, (owner, CaptureKind::Observed)),
                            }
                            state.changed.notify_all();
                            Ok(())
                        },
                    )
                        as Box<CustomStructureChangedEventHandlerFn>)
                        .into();
                    let event_cache = a
                        .create_cache_request()
                        .and_then(|cache| {
                            cache.set_tree_scope(TreeScope::Element)?;
                            cache.add_property(UIProperty::RuntimeId)?;
                            Ok(cache)
                        })
                        .ok();
                    let p = a.add_property_changed_event_handler(
                        &element,
                        TreeScope::Subtree,
                        event_cache.as_ref(),
                        &property,
                        &[
                            UIProperty::Name,
                            UIProperty::BoundingRectangle,
                            UIProperty::AutomationId,
                        ],
                    );
                    let t = a.add_structure_changed_event_handler(
                        &element,
                        TreeScope::Subtree,
                        event_cache.as_ref(),
                        &structure,
                    );
                    if p.is_err() || t.is_err() {
                        log::warn!(
                            "Some window events unavailable; age validation remains enabled"
                        );
                    }
                    subscriptions.insert(owner, (element, property, structure));
                    // Only already observed contents need a startup repair; untouched windows stay lazy.
                    let mut s = shared.state.lock().unwrap();
                    if s.tree.coverage(owner).is_some_and(|c| c.children_observed) {
                        mark(&mut s, owner, CaptureKind::Observed);
                    }
                    shared.changed.notify_all();
                }
            }
            place_arrivals(&shared, walker.as_ref(), &arrivals);
            if let Some(monitor) = &mut monitor {
                let events = monitor.check_for_events();
                let overflow = monitor.take_overflow();
                if overflow || !events.is_empty() {
                    let mut s = shared.state.lock().unwrap();
                    if overflow {
                        mark(&mut s, 0, CaptureKind::Children);
                        for window in s.tree.children(0).to_vec() {
                            mark_event(&mut s, "WinEventOverflow", (window, CaptureKind::Observed));
                        }
                    }
                    let mut handles = HashMap::new();
                    for element in s.tree.get_elements() {
                        let handle = element.get_element_props().get_handle();
                        // Desktop membership is handled separately from windows.
                        if handle != 0 && element.get_tree_index() != 0 {
                            handles.entry(handle).or_insert(element.get_tree_index());
                        }
                    }
                    // Repetitions within one batch add nothing.
                    let mut seen = HashSet::new();
                    for event in events {
                        if event.object_id < 0 && event.object_id != -4 {
                            continue;
                        }
                        let hwnd = event.get_hwnd();
                        let window_object = event.object_id == 0;
                        if !seen.insert((event.get_event(), window_object, hwnd.0 as isize))
                            || excluded_window(hwnd.0 as isize, excluded_process)
                        {
                            continue;
                        }
                        // SAFETY: read-only query; stale handles are reported as hidden.
                        let visible = unsafe {
                            windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd)
                        }
                        .as_bool();
                        if let Some(region) = event_scope::native_change(
                            &s.tree,
                            event.get_event(),
                            window_object,
                            native_source(&handles, hwnd),
                            visible,
                        ) {
                            mark_event(&mut s, event.get_event(), region);
                        }
                    }
                    shared.changed.notify_all();
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        if let Some(a) = automation {
            let _ = a.remove_all_event_handlers();
        }
        drop(subscriptions);
        drop(desktop_handler);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Observation, SaveUIElement};
    fn obs(id: i32, children: Option<Vec<Observation>>) -> Observation {
        Observation {
            gap: crate::MembershipGap::None,
            properties: SaveUIElement::fixture(id, if id == 1 { "Desktop" } else { "App" }, "Pane"),
            children,
        }
    }
    #[test]
    fn explicit_locator_verification_refreshes_all_windows_and_pins_target() {
        struct Replay {
            tree: UITree,
            calls: Arc<Mutex<Vec<(Vec<i32>, CaptureKind)>>>,
        }
        impl Capture for Replay {
            fn capture(
                &mut self,
                request: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let raw = request
                    .target
                    .as_ref()
                    .map(|p| p.get_runtime_id().to_vec())
                    .unwrap_or(vec![42, 1]);
                self.calls.lock().unwrap().push((raw.clone(), request.kind));
                let id = self.tree.index_for_id(&raw).ok_or("target absent")?;
                let mut result = self.tree.observation(id);
                if request.kind == CaptureKind::Children {
                    for child in result.children.iter_mut().flatten() {
                        child.children = None;
                    }
                }
                Ok(result)
            }
        }
        let mut other = obs(4, Some(vec![]));
        other.properties = SaveUIElement::fixture(4, "Other", "Window");
        let tree = UITree::from_observation(obs(
            1,
            Some(vec![obs(2, Some(vec![obs(3, Some(vec![]))])), other]),
        ))
        .unwrap();
        let identity = tree.node(tree.index_for_id(&[42, 3]).unwrap()).1.identity();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let replay = tree.clone();
        let recorded = calls.clone();
        let service = TreeService::with_capture(tree, move || Replay {
            tree: replay,
            calls: recorded,
        });
        let (fresh, target) = service
            .verify_locator(&identity, Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(fresh.node(target).1.identity(), identity);
        assert!(
            fresh
                .get_reusable_locator(target, false)
                .unwrap()
                .snapshot_unique
        );
        let records = calls.lock().unwrap();
        for id in [2, 4] {
            assert!(records.contains(&(vec![42, id], CaptureKind::Subtree)));
        }
        assert!(records.contains(&(vec![42, 1], CaptureKind::Children)));
        drop(records);
        let absent = SaveUIElement::fixture(999, "App", "Pane").identity();
        assert!(
            service
                .verify_locator(&absent, Instant::now() + Duration::from_secs(2))
                .unwrap_err()
                .reason
                .contains("disappeared")
        );
    }
    #[test]
    fn snapshot_only_actions_and_descendants_fail_closed_across_refresh() {
        let rows = || {
            obs(
                1,
                Some(vec![obs(
                    2,
                    Some(vec![
                        obs(-122, Some(vec![obs(-11, Some(vec![]))])),
                        obs(-122, Some(vec![obs(-11, Some(vec![]))])),
                        obs(5, Some(vec![])),
                    ]),
                )]),
            )
        };
        let service =
            TreeService::with_capture(UITree::from_observation(rows()).unwrap(), || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            });
        let tree = service.snapshot();
        let weak = tree.indices_for_id(&[42, -122]);
        for raw in [[42, -122], [42, -11]] {
            for token in tree.indices_for_id(&raw) {
                assert!(
                    service
                        .live_request(&raw, Some(token))
                        .unwrap_err()
                        .contains("snapshot-only")
                );
            }
        }
        let healthy = tree.index_for_id(&[42, 5]).unwrap();
        assert!(service.live_request(&[42, 5], Some(healthy)).is_ok());
        {
            let mut s = service.shared.state.lock().unwrap();
            mark(&mut s, weak[0], CaptureKind::Properties);
            let parent = s.tree.index_for_id(&[42, 2]).unwrap();
            assert_eq!(s.dirty[&parent].kind, CaptureKind::Observed);
            assert!(!s.dirty.contains_key(&weak[0]));
            Arc::make_mut(&mut s.tree).commit(0, rows()).unwrap();
        }
        for token in weak {
            assert!(service.live_request(&[42, -122], Some(token)).is_err());
        }
        assert!(service.live_request(&[42, 5], Some(healthy)).is_ok());
    }

    #[test]
    fn compared_point_snapshot_can_generate_locator_but_never_resolve_actions() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let mut props =
            SaveUIElement::fixture(3, "Static Data", "Menu").without_provider_identity();
        props.mark_snapshot_only();
        let mut window = obs(
            2,
            Some(vec![Observation {
                gap: crate::MembershipGap::None,
                properties: props,
                children: None,
            }]),
        );
        window.qualify(None);
        let target = window.children.as_ref().unwrap()[0].properties.identity();
        let desktop = service.snapshot().node(0).1.identity();
        assert!(
            service
                .publish_point_partial(
                    &desktop,
                    window.clone(),
                    &target,
                    456,
                    0,
                    Instant::now() + Duration::from_secs(2),
                    &[],
                    false,
                )
                .is_err(),
            "ordinary publication must still reject snapshot-only targets"
        );
        let (tree, index) = service
            .publish_point_partial(
                &desktop,
                window,
                &target,
                456,
                0,
                Instant::now() + Duration::from_secs(2),
                &[],
                true,
            )
            .unwrap();
        assert!(!tree.node(index).1.identity().is_resolvable());
        assert!(tree.get_reusable_locator(index, false).is_ok());
        assert!(service.live_request(&[], Some(index)).is_err());
        assert!(
            service
                .verify_locator(&target, Instant::now() + Duration::from_secs(2))
                .unwrap_err()
                .reason
                .contains("cannot be pinned")
        );
        let locator = tree.get_reusable_locator(index, false).unwrap();
        assert!(locator.xpath.ends_with("//Menu[@Name='Static Data']"));
        assert!(!locator.snapshot_unique);
    }

    #[test]
    fn point_partial_publication_never_certifies_membership() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let desktop = service.snapshot().node(0).1.identity();
        let mut window = obs(
            2,
            Some(vec![
                obs(3, Some(vec![obs(4, Some(vec![]))])),
                obs(5, Some(vec![])),
            ]),
        );
        window.qualify(None);
        let parent = window.properties.identity();
        let target = window.children.as_ref().unwrap()[0]
            .children
            .as_ref()
            .unwrap()[0]
            .properties
            .identity();
        let (mut tree, id) = service
            .publish_point_partial(
                &desktop,
                window,
                &target,
                456,
                0,
                Instant::now() + Duration::from_secs(2),
                &[parent.clone()],
                false,
            )
            .unwrap();
        let window_id = tree.index_for_identity(&parent).unwrap();
        assert!(!tree.coverage(window_id).unwrap().children_observed);
        assert!(
            tree.coverage(window_id)
                .unwrap()
                .children_observed_at
                .is_none()
        );
        assert!(!tree.has_complete_subtree(window_id));
        assert!(tree.index_for_id(&[42, 5]).is_some());
        for simple in [false, true] {
            let xpath = tree.get_snapshot_xpath_for_element(id, simple).unwrap();
            assert_eq!(xpath, format!("//*[@NodeKey='{}']", target.key()));
            assert_eq!(tree.query(&xpath).unwrap().len(), 1);
        }
        assert!(
            !service
                .snapshot()
                .coverage(window_id)
                .unwrap()
                .children_observed
        );
        tree.commit(window_id, obs(2, None)).unwrap();
        assert!(!tree.coverage(window_id).unwrap().children_observed);
        tree.commit(window_id, obs(2, Some(vec![obs(5, Some(vec![]))])))
            .unwrap();
        assert!(tree.coverage(window_id).unwrap().children_observed);
        assert!(tree.index_for_identity(&target).is_none());
    }
    #[test]
    fn point_publication_preserves_membership_and_rejects_excluded_or_wrong_desktop() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let desktop = service.snapshot().node(0).1.identity();
        let membership = service.snapshot().coverage(0).unwrap().children_observed_at;
        let window = obs(3, Some(vec![obs(4, None)]));
        let target = window.children.as_ref().unwrap()[0].properties.identity();
        let deadline = Instant::now() + Duration::from_secs(2);
        service.shared.state.lock().unwrap().excluded_process = Some(123);
        assert!(
            service
                .publish_point(&desktop, window.clone(), &target, 123, 0, deadline)
                .is_err()
        );
        assert!(
            service
                .publish_point(&target, window.clone(), &target, 456, 0, deadline)
                .is_err()
        );
        let (tree, _) = service
            .publish_point(&desktop, window, &target, 456, 0, deadline)
            .unwrap();
        assert_eq!(tree.coverage(0).unwrap().children_observed_at, membership);
        assert!(tree.index_for_id(&[42, 2]).is_some());
        assert!(
            !tree
                .coverage(tree.index_for_id(&[42, 4]).unwrap())
                .unwrap()
                .children_observed
        );
    }

    #[test]
    fn point_publication_bypasses_and_supersedes_inflight_window_capture() {
        use std::sync::mpsc;
        struct Blocked {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl Capture for Blocked {
            fn capture(
                &mut self,
                _: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                self.started.send(()).unwrap();
                self.release
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|e| e.to_string())?;
                Ok(obs(2, Some(vec![])))
            }
        }
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            move || Blocked {
                started: started_tx,
                release: release_rx,
            },
        );
        let window = service.snapshot().index_for_id(&[42, 2]).unwrap();
        service.invalidate(window, CaptureKind::Subtree);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let epoch = service.point_capture_context().0;
        let desktop = service.snapshot().node(0).1.identity();
        let patch = obs(2, Some(vec![obs(4, None)]));
        let target = patch.children.as_ref().unwrap()[0].properties.identity();
        service
            .publish_point(
                &desktop,
                patch,
                &target,
                456,
                epoch,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        release.send(()).unwrap();
        // A second capture can start only after the first result was discarded.
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(service.snapshot().index_for_id(&[42, 4]).is_some());
        assert!(
            service
                .shared
                .state
                .lock()
                .unwrap()
                .dirty
                .contains_key(&window)
        );
        drop(release);
    }

    #[test]
    fn point_invalidation_history_survives_background_recovery() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![obs(4, None)]))]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let desktop = service.snapshot().node(0).1.identity();
        let patch = obs(2, Some(vec![obs(4, None)]));
        let target = patch.children.as_ref().unwrap()[0].properties.identity();
        let epoch = service.point_capture_context().0;
        {
            let mut s = service.shared.state.lock().unwrap();
            let window = s.tree.index_for_id(&[42, 2]).unwrap();
            mark(&mut s, window, CaptureKind::Properties);
            s.dirty.clear(); // Simulate background recovery while point capture runs.
        }
        assert!(
            service
                .publish_point(
                    &desktop,
                    patch,
                    &target,
                    456,
                    epoch,
                    Instant::now() + Duration::from_secs(1)
                )
                .unwrap_err()
                .to_string()
                .contains("invalidated")
        );
    }
    #[test]
    fn action_requests_preserve_occurrence_context_and_desktop_anchor() {
        let mut desktop = obs(1, Some(vec![obs(2, Some(vec![]))]));
        desktop.properties = desktop.properties.with_handle(111);
        let service =
            TreeService::with_capture(UITree::from_observation(desktop).unwrap(), || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            });
        let index = service.snapshot().index_for_id(&[42, 2]).unwrap();
        let (capture, token) = service.live_request(&[42, 2], Some(index)).unwrap();
        assert_eq!(token, index);
        let identity = capture.target.unwrap().identity();
        assert_eq!(identity.ancestor.as_deref(), capture.path.first());
        assert_eq!(capture.path.last(), Some(&identity));
        assert_eq!(capture.path[0].handle, 111);
        {
            let mut s = service.shared.state.lock().unwrap();
            let mut removed = obs(1, Some(vec![]));
            removed.properties = removed.properties.with_handle(111);
            Arc::make_mut(&mut s.tree).commit(0, removed).unwrap();
        }
        assert!(service.live_request(&[42, 2], Some(index)).is_err());
    }

    #[test]
    fn repeated_gui_expansion_is_one_shallow_capture_with_lazy_grandchildren() {
        use std::sync::mpsc;
        struct Expansion {
            started: mpsc::Sender<CaptureKind>,
            release: mpsc::Receiver<()>,
        }
        impl Capture for Expansion {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                self.started.send(r.kind).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(obs(2, Some(vec![obs(4, None)])))
            }
        }
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let tree =
            UITree::from_observation(obs(1, Some(vec![obs(2, None), obs(3, None)]))).unwrap();
        let target = tree.index_for_id(&[42, 2]).unwrap();
        let sibling = tree.index_for_id(&[42, 3]).unwrap();
        let revision = tree.revision();
        let service = TreeService::with_capture(tree, move || Expansion {
            started: started_tx,
            release: release_rx,
        });
        service.request_children(target);
        assert_eq!(
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            CaptureKind::Children
        );
        for _ in 0..100 {
            service.request_children(target);
        }
        release.send(()).unwrap();
        let mut s = service.shared.state.lock().unwrap();
        while s.tree.revision() == revision {
            let (next, timeout) = service
                .shared
                .changed
                .wait_timeout(s, Duration::from_secs(2))
                .unwrap();
            s = next;
            assert!(!timeout.timed_out(), "Expansion did not publish");
        }
        assert!(
            s.dirty.is_empty(),
            "Repeated frames queued duplicate captures"
        );
        assert!(started.try_recv().is_err());
        assert!(s.tree.coverage(target).unwrap().children_observed);
        assert!(!s.tree.coverage(sibling).unwrap().children_observed);
        let child = s.tree.index_for_id(&[42, 4]).unwrap();
        assert!(!s.tree.coverage(child).unwrap().children_observed);
        assert_eq!(s.tree.get_elements().len(), 4);
    }

    #[test]
    fn repeated_row_action_requests_keep_exact_parent_paths_and_removed_tokens_fail() {
        let row = |id| obs(id, Some(vec![obs(-11, Some(vec![]))]));
        let mut table = obs(2, Some(vec![row(-54), row(-56)]));
        table.properties = table.properties.with_handle(222);
        let tree = UITree::from_observation(obs(1, Some(vec![table]))).unwrap();
        let fields = tree.indices_for_id(&[42, -11]);
        let service = TreeService::with_capture(tree, || Fake {
            calls: Arc::default(),
            delay: Duration::ZERO,
        });
        assert!(service.live_request(&[42, -11], None).is_err());
        for (&token, row_id) in fields.iter().zip([-54, -56]) {
            let (request, resolved) = service.live_request(&[42, -11], Some(token)).unwrap();
            assert_eq!(token, resolved);
            assert_eq!(request.path[1].runtime_id, vec![42, row_id]);
            assert_eq!(
                request.path.last().unwrap().ancestor.as_deref(),
                Some(&request.path[1])
            );
            assert_eq!(
                request.target.unwrap().identity(),
                *request.path.last().unwrap()
            );
        }
        let snapshot = service.snapshot();
        let mut patch = snapshot.observation(snapshot.index_for_id(&[42, 2]).unwrap());
        patch.children.as_mut().unwrap().remove(0);
        Arc::make_mut(&mut service.shared.state.lock().unwrap().tree)
            .commit(snapshot.index_for_id(&[42, 2]).unwrap(), patch)
            .unwrap();
        assert!(service.live_request(&[42, -11], Some(fields[0])).is_err());
        assert!(service.live_request(&[42, -11], Some(fields[1])).is_ok());
    }
    struct Fake {
        calls: Arc<Mutex<Vec<CaptureKind>>>,
        delay: Duration,
    }
    impl Capture for Fake {
        fn capture(&mut self, r: &CaptureRequest, _: &AtomicBool) -> Result<Observation, String> {
            self.calls.lock().unwrap().push(r.kind);
            thread::sleep(self.delay);
            let p = r
                .target
                .clone()
                .unwrap_or_else(|| SaveUIElement::fixture(1, "Desktop", "Pane"));
            Ok(Observation {
                gap: crate::MembershipGap::None,
                properties: p,
                children: if r.kind == CaptureKind::Properties {
                    None
                } else {
                    Some(vec![])
                },
            })
        }
    }
    #[test]
    fn clean_cache_does_not_capture() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![]))).unwrap(),
            move || Fake {
                calls: c,
                delay: Duration::ZERO,
            },
        );
        service.ensure(None, Instant::now()).unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }
    #[test]
    fn closure_reconciles_only_parent_membership() {
        type ParentCapture = (CaptureKind, Vec<i32>);
        struct RecordParent(Arc<Mutex<Vec<ParentCapture>>>);
        impl Capture for RecordParent {
            fn capture(
                &mut self,
                request: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let properties = request
                    .target
                    .clone()
                    .unwrap_or_else(|| SaveUIElement::fixture(1, "Desktop", "Pane"));
                self.0
                    .lock()
                    .unwrap()
                    .push((request.kind, properties.get_runtime_id().to_vec()));
                Ok(Observation {
                    gap: crate::MembershipGap::None,
                    properties,
                    children: Some(vec![]),
                })
            }
        }
        for (target, parent_id) in [(2, 1), (3, 2)] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let captured = calls.clone();
            let service = TreeService::with_capture(
                UITree::from_observation(obs(
                    1,
                    Some(vec![obs(2, Some(vec![obs(3, Some(vec![]))]))]),
                ))
                .unwrap(),
                move || RecordParent(captured),
            );
            service.invalidate_parent_membership(&[42, target]);
            service
                .ensure(Some("App"), Instant::now() + Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                *calls.lock().unwrap(),
                vec![(CaptureKind::Children, vec![42, parent_id])]
            );
            assert!(service.snapshot().index_for_id(&[42, target]).is_none());
        }
    }
    #[test]
    fn aliased_runtime_id_actions_require_token_and_keep_qualified_path() {
        let mut popup = obs(3, Some(vec![]));
        popup.properties = popup.properties.with_handle(111);
        let mut input = obs(3, Some(vec![obs(4, Some(vec![]))]));
        input.properties = input.properties.with_handle(222);
        let tree = UITree::from_observation(obs(
            1,
            Some(vec![obs(2, Some(vec![popup.clone(), input.clone()]))]),
        ))
        .unwrap();
        let popup_token = tree
            .index_for_identity(&popup.properties.identity())
            .unwrap();
        let input_token = tree
            .index_for_identity(&input.properties.identity())
            .unwrap();
        let child_token = tree.index_for_id(&[42, 4]).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let service = TreeService::with_capture(tree, move || Fake {
            calls,
            delay: Duration::ZERO,
        });
        assert!(
            service
                .live_request(&[42, 3], None)
                .unwrap_err()
                .contains("ambiguous")
        );
        for (token, handle) in [(popup_token, 111), (input_token, 222)] {
            let (request, _) = service.live_request(&[42, 3], Some(token)).unwrap();
            assert_eq!(request.target.unwrap().get_handle(), handle);
            assert_eq!(request.path.last().unwrap().handle, handle);
        }
        let (request, _) = service.live_request(&[42, 4], Some(child_token)).unwrap();
        assert!(
            request
                .path
                .iter()
                .any(|identity| identity.runtime_id == [42, 3] && identity.handle == 222)
        );
        {
            let mut s = service.shared.state.lock().unwrap();
            let owner = s.tree.index_for_id(&[42, 2]).unwrap();
            Arc::make_mut(&mut s.tree)
                .commit(owner, obs(2, Some(vec![input])))
                .unwrap();
        }
        assert!(
            service
                .live_request(&[42, 3], Some(popup_token))
                .unwrap_err()
                .contains("removed or replaced")
        );
        assert_eq!(
            service
                .live_request(&[42, 3], Some(input_token))
                .unwrap()
                .0
                .target
                .unwrap()
                .get_handle(),
            222
        );
    }

    #[test]
    fn obsolete_action_token_rejects_reused_runtime_id_without_provider_calls() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![]))]))).unwrap(),
            move || Fake {
                calls: c,
                delay: Duration::ZERO,
            },
        );
        let old = service.snapshot().index_for_id(&[42, 2]).unwrap();
        {
            let mut state = service.shared.state.lock().unwrap();
            Arc::make_mut(&mut state.tree)
                .commit(0, obs(1, Some(vec![])))
                .unwrap();
            Arc::make_mut(&mut state.tree)
                .commit(0, obs(1, Some(vec![obs(2, Some(vec![]))])))
                .unwrap();
        }
        assert!(
            service
                .resolve_live_expected(&[42, 2], Some(old))
                .unwrap_err()
                .contains("replaced")
        );
        assert!(calls.lock().unwrap().is_empty());
    }
    #[test]
    fn dirty_query_deadline_reports_stale_and_shared_job_survives() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![]))]))).unwrap(),
            move || Fake {
                calls: c,
                delay: Duration::from_millis(100),
            },
        );
        service.invalidate(1, CaptureKind::Properties);
        let start = Instant::now();
        assert!(
            service
                .ensure(Some("App"), start + Duration::from_millis(10))
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_millis(90));
        service
            .ensure(Some("App"), Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![CaptureKind::Properties]);
    }

    #[test]
    fn concurrent_waiters_share_one_repair() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![]))]))).unwrap(),
            move || Fake {
                calls: captured,
                delay: Duration::from_millis(100),
            },
        );
        service.invalidate(1, CaptureKind::Properties);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let service = service.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    service
                        .ensure(Some("App"), Instant::now() + Duration::from_secs(2))
                        .unwrap();
                    service.snapshot().revision()
                })
            })
            .collect();
        barrier.wait();
        let revisions: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(revisions[0], revisions[1]);
        assert_eq!(*calls.lock().unwrap(), vec![CaptureKind::Properties]);
    }

    #[test]
    fn events_during_capture_remain_dirty() {
        use std::sync::mpsc;
        struct Paused {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Capture for Paused {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.started.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(Observation {
                    gap: crate::MembershipGap::None,
                    properties: r.target.clone().unwrap(),
                    children: None,
                })
            }
        }
        let (tx, rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![]))]))).unwrap(),
            move || Paused {
                started: tx,
                release: wait,
                calls: c,
            },
        );
        service.invalidate(1, CaptureKind::Properties);
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        service.invalidate(1, CaptureKind::Properties);
        release.send(()).unwrap();
        service
            .ensure(Some("App"), Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failure_preserves_revision_and_reports_reason() {
        struct Failed;
        impl Capture for Failed {
            fn capture(
                &mut self,
                _: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                Err("provider unavailable".into())
            }
        }
        let tree = UITree::from_observation(obs(1, Some(vec![]))).unwrap();
        let revision = tree.revision();
        let service = TreeService::with_capture(tree, || Failed);
        service.invalidate(0, CaptureKind::Children);
        let error = service
            .ensure(None, Instant::now() + Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(error.revision, revision);
        assert_eq!(service.snapshot().revision(), revision);
        assert!(error.reason.contains("provider unavailable"));
    }

    #[test]
    fn retry_delay_doubles_up_to_the_limit_for_its_audience() {
        let seconds = |waited_for| {
            [0, 1, 2, 3, 4, 7, 8, u32::MAX].map(|n| retry_delay(n, waited_for).as_secs())
        };
        assert_eq!(seconds(false), [1, 1, 2, 4, 8, 60, 60, 60]);
        assert_eq!(seconds(true), [1, 1, 2, 4, 5, 5, 5, 5]);
    }

    /// Desktop 1 with windows 2 and 3; window 2 fails until `fixed`.
    fn failing_window() -> (TreeService, usize, Arc<AtomicBool>) {
        struct Failing(Arc<AtomicBool>);
        impl Capture for Failing {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                match r.target.as_ref().unwrap().get_runtime_id()[1] {
                    1 => Ok(obs(1, Some(vec![obs(2, None), obs(3, None)]))),
                    2 if !self.0.load(Ordering::SeqCst) => Err("provider unavailable".into()),
                    id => Ok(obs(id, Some(vec![]))),
                }
            }
        }
        let fixed = Arc::new(AtomicBool::new(false));
        let capture_fixed = fixed.clone();
        let mut other = obs(3, Some(vec![]));
        other.properties = SaveUIElement::fixture(3, "Other", "Pane");
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![])), other]))).unwrap(),
            move || Failing(capture_fixed),
        );
        let window = service.snapshot().index_for_id(&[42, 2]).unwrap();
        service.invalidate(window, CaptureKind::Subtree);
        (service, window, fixed)
    }
    /// Waits for `failures` consecutive failures with no other repair pending.
    fn wait_failures(service: &TreeService, window: usize, failures: u32) -> Dirty {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut s = service.shared.state.lock().unwrap();
        loop {
            if let Some(d) = s.dirty.get(&window)
                && d.failures == failures
                && s.dirty.len() == 1
            {
                return d.clone();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "expected {failures} failures");
            s = service.shared.changed.wait_timeout(s, remaining).unwrap().0;
        }
    }
    /// Pretends the window has failed often and is due now, then lets it fail again.
    fn back_off(service: &TreeService, window: usize) -> Dirty {
        wait_failures(service, window, 1);
        {
            let mut s = service.shared.state.lock().unwrap();
            let d = s.dirty.get_mut(&window).unwrap();
            d.failures = 9;
            d.retry_at = Instant::now();
        }
        service.shared.changed.notify_all();
        let d = wait_failures(service, window, 10);
        assert_eq!(d.retry_at - d.failed_at.unwrap(), MAX_BACKGROUND_RETRY);
        d
    }

    #[test]
    fn events_and_unrelated_queries_do_not_shorten_a_background_backoff() {
        let (service, window, _) = failing_window();
        let before = back_off(&service, window);
        service.invalidate(window, CaptureKind::Subtree);
        service.invalidate_action(&[42, 2]);
        service
            .ensure(Some("Other"), Instant::now() + Duration::from_secs(2))
            .unwrap();
        let after = wait_failures(&service, window, 10);
        assert_eq!(after.retry_at, before.retry_at);
    }

    #[test]
    fn a_query_bypasses_the_backoff_and_recovery_clears_it() {
        let (service, window, fixed) = failing_window();
        back_off(&service, window);
        fixed.store(true, Ordering::SeqCst);
        service
            .ensure(Some("App"), Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(service.shared.state.lock().unwrap().dirty.is_empty());
    }

    #[test]
    fn failures_during_a_wait_use_the_shorter_limit() {
        let (service, window, _) = failing_window();
        back_off(&service, window);
        let error = service
            .ensure(Some("App"), Instant::now() + Duration::from_millis(1500))
            .unwrap_err();
        assert!(error.reason.contains("provider unavailable"));
        let d = wait_failures(&service, window, 11);
        assert_eq!(d.retry_at - d.failed_at.unwrap(), MAX_WAITED_RETRY);
    }

    #[test]
    fn explicit_refresh_retries_immediately_with_a_clean_history() {
        let (service, window, _) = failing_window();
        let first = back_off(&service, window).failed_at.unwrap();
        service.request_region(window);
        let d = wait_failures(&service, window, 1);
        assert!(d.failed_at.unwrap() - first < FIRST_RETRY);
        assert_eq!(d.retry_at - d.failed_at.unwrap(), FIRST_RETRY);
    }

    #[test]
    fn an_expanded_branch_limits_the_backoff_without_spinning() {
        let (service, window, _) = failing_window();
        let failed_at = back_off(&service, window).failed_at.unwrap();
        for _ in 0..100 {
            service.request_children(window); // once per rendered frame
        }
        let d = wait_failures(&service, window, 10);
        assert_eq!(d.retry_at, failed_at + MAX_WAITED_RETRY);
    }

    #[test]
    fn truncated_membership_is_retried_narrowly_and_never_certified() {
        // Window 2 holds list 3, whose enumeration breaks off until `fixed`.
        struct Broken {
            fixed: Arc<AtomicBool>,
            calls: Arc<Mutex<Vec<(i32, CaptureKind)>>>,
        }
        impl Capture for Broken {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let id = r.target.as_ref().unwrap().get_runtime_id()[1];
                self.calls.lock().unwrap().push((id, r.kind));
                let mut list = obs(3, Some(vec![obs(4, Some(vec![]))]));
                if !self.fixed.load(Ordering::SeqCst) {
                    list.gap = crate::MembershipGap::Truncated;
                }
                Ok(match id {
                    1 => obs(1, Some(vec![obs(2, None)])),
                    2 => obs(2, Some(vec![list])),
                    _ => list,
                })
            }
        }
        let fixed = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (f, c) = (fixed.clone(), calls.clone());
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            move || Broken { fixed: f, calls: c },
        );
        let error = service
            .ensure(None, Instant::now() + Duration::from_millis(500))
            .unwrap_err();
        assert!(error.reason.contains("became unavailable"), "{error}");
        assert_eq!(
            *calls.lock().unwrap(),
            [(2, CaptureKind::Subtree)],
            "a waiting query must not spin on the broken node"
        );
        let list = service.snapshot().index_for_id(&[42, 3]).unwrap();
        wait_failures(&service, list, 1);
        let d = wait_failures(&service, list, 2);
        assert_eq!(d.retry_at - d.failed_at.unwrap(), Duration::from_secs(2));
        assert!(service.snapshot().index_for_id(&[42, 4]).is_some());
        fixed.store(true, Ordering::SeqCst);
        service
            .ensure(None, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(
            !calls.lock().unwrap()[1..].contains(&(2, CaptureKind::Subtree)),
            "only the broken node is recaptured"
        );
        assert!(calls.lock().unwrap().contains(&(3, CaptureKind::Children)));
    }

    #[test]
    fn rejected_commit_error_survives_parent_repair_until_region_recovers() {
        struct RejectUntilFixed(Arc<AtomicBool>);
        impl Capture for RejectUntilFixed {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let id = r.target.as_ref().unwrap().get_runtime_id()[1];
                Ok(if id == 1 {
                    obs(1, Some(vec![obs(2, None), obs(3, None)]))
                } else if id == 2 && !self.0.load(Ordering::SeqCst) {
                    obs(99, Some(vec![])) // Invalid target, not tolerable provider ambiguity.
                } else {
                    obs(id, Some(vec![]))
                })
            }
        }
        let fixed = Arc::new(AtomicBool::new(false));
        let capture_fixed = fixed.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(
                1,
                Some(vec![obs(2, Some(vec![])), obs(3, Some(vec![]))]),
            ))
            .unwrap(),
            move || RejectUntilFixed(capture_fixed),
        );
        let target = service.snapshot().index_for_id(&[42, 2]).unwrap();
        let revision = service.snapshot().revision();
        service.invalidate(target, CaptureKind::Subtree);
        let deadline = Instant::now() + Duration::from_secs(3);
        {
            let mut state = service.shared.state.lock().unwrap();
            while state.tree.revision() == revision || state.dirty.contains_key(&0) {
                assert!(Instant::now() < deadline, "parent repair did not complete");
                state = service
                    .shared
                    .changed
                    .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0;
            }
            assert!(
                state.dirty[&target]
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("identity changed")
            );
            mark(&mut state, target, CaptureKind::Subtree);
            assert!(
                state.dirty[&target].error.is_some(),
                "invalidation must preserve the error"
            );
            assert!(region_errors(&state, |id, _| id != target).is_empty());
        }
        let error = service.ensure(None, Instant::now()).unwrap_err();
        assert!(error.reason.contains("identity changed"));
        assert!(error.reason.contains(&format!("target={target}")));
        fixed.store(true, Ordering::SeqCst);
        {
            let mut state = service.shared.state.lock().unwrap();
            state.dirty.get_mut(&target).unwrap().retry_at = Instant::now();
        }
        service.shared.changed.notify_all();
        service
            .ensure(None, Instant::now() + Duration::from_secs(3))
            .unwrap();
        let state = service.shared.state.lock().unwrap();
        assert!(region_errors(&state, |_, _| true).is_empty());
    }

    #[test]
    fn dirty_coalescing_preserves_granularity() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![obs(3, Some(vec![]))]))])))
                .unwrap(),
            move || Fake {
                calls,
                delay: Duration::ZERO,
            },
        );
        let mut s = service.shared.state.lock().unwrap();
        mark(&mut s, 1, CaptureKind::Properties);
        mark(&mut s, 2, CaptureKind::Properties);
        assert_eq!(s.dirty.len(), 2); // ancestor properties don't cover descendants
        mark(&mut s, 1, CaptureKind::Subtree);
        let epoch = s.epoch;
        mark(&mut s, 2, CaptureKind::Properties);
        assert!(s.dirty[&1].epoch > epoch);
        mark(&mut s, 0, CaptureKind::Subtree);
        assert_eq!(s.dirty[&0].kind, CaptureKind::Children);
    }

    /// Serves a fixed desktop exactly within the requested scope.
    struct Exact {
        live: Observation,
        calls: Arc<Mutex<Vec<(i32, CaptureKind)>>>,
    }
    impl Capture for Exact {
        fn capture(&mut self, r: &CaptureRequest, _: &AtomicBool) -> Result<Observation, String> {
            fn find(node: &Observation, id: &[i32]) -> Option<Observation> {
                if node.properties.get_runtime_id() == id {
                    return Some(node.clone());
                }
                node.children.iter().flatten().find_map(|c| find(c, id))
            }
            let id = r.target.as_ref().unwrap().get_runtime_id();
            self.calls.lock().unwrap().push((id[1], r.kind));
            let mut found = find(&self.live, id).ok_or("gone")?;
            match r.kind {
                CaptureKind::Properties => found.children = None,
                CaptureKind::Children => {
                    for child in found.children.iter_mut().flatten() {
                        child.children = None;
                    }
                }
                CaptureKind::Observed => found = ObservedScope::apply(r.observed.as_ref(), &found),
                CaptureKind::Subtree => {}
            }
            Ok(found)
        }
    }
    fn wait_clean(service: &TreeService) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut s = service.shared.state.lock().unwrap();
        while !s.dirty.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "repairs did not finish: {:?}",
                s.dirty
            );
            s = service.shared.changed.wait_timeout(s, remaining).unwrap().0;
        }
    }

    #[test]
    fn an_event_refreshes_what_was_read_and_a_query_reads_the_rest() {
        let leaf = |id| obs(id, Some(vec![]));
        let live = obs(
            1,
            Some(vec![obs(
                2,
                Some(vec![leaf(3), obs(4, Some(vec![leaf(5)]))]),
            )]),
        );
        let known = obs(
            1,
            Some(vec![obs(2, Some(vec![leaf(3), obs(4, None), leaf(6)]))]),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let service = TreeService::with_capture(UITree::from_observation(known).unwrap(), || {
            Exact { live, calls: c }
        });
        let window = service.snapshot().index_for_id(&[42, 2]).unwrap();
        service.invalidate(window, CaptureKind::Observed);
        wait_clean(&service);
        let tree = service.snapshot();
        assert!(tree.index_for_id(&[42, 6]).is_none(), "removal is noticed");
        assert!(tree.index_for_id(&[42, 5]).is_none(), "unread stays unread");
        let tree = service
            .ensure(None, Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(tree.index_for_id(&[42, 5]).is_some());
        assert_eq!(
            *calls.lock().unwrap(),
            [(2, CaptureKind::Observed), (4, CaptureKind::Subtree)]
        );
    }

    #[test]
    fn a_pending_read_survives_an_event_repair_of_its_window() {
        let live = obs(
            1,
            Some(vec![obs(2, Some(vec![obs(3, Some(vec![obs(4, None)]))]))]),
        );
        let known = obs(1, Some(vec![obs(2, Some(vec![obs(3, None)]))]));
        let service =
            TreeService::with_capture(UITree::from_observation(known).unwrap(), || Exact {
                live,
                calls: Arc::default(),
            });
        let [window, list] = [2, 3].map(|id| service.snapshot().index_for_id(&[42, id]).unwrap());
        {
            let mut s = service.shared.state.lock().unwrap();
            mark(&mut s, list, CaptureKind::Properties);
            mark(&mut s, window, CaptureKind::Observed);
            mark(&mut s, list, CaptureKind::Children); // expanded in UI Explore
            assert_eq!(s.dirty[&list].kind, CaptureKind::Children);
        }
        wait_clean(&service);
        assert!(service.snapshot().index_for_id(&[42, 4]).is_some());
    }

    /// Window 2 > lists 3 and 4; the first capture of the window blocks until
    /// released, then returns what it read before.
    #[test]
    fn events_during_a_capture_are_repaired_individually() {
        struct Slow {
            started: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
            calls: Arc<Mutex<Vec<(i32, CaptureKind)>>>,
        }
        let leaf = |id| obs(id, Some(vec![]));
        impl Capture for Slow {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let leaf = |id| obs(id, Some(vec![]));
                let id = r.target.as_ref().unwrap().get_runtime_id()[1];
                self.calls.lock().unwrap().push((id, r.kind));
                if id == 2 {
                    self.started.send(()).unwrap();
                    self.release.recv().unwrap();
                    return Ok(obs(2, Some(vec![leaf(3), leaf(4), leaf(5)])));
                }
                Ok(leaf(id))
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let c = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![leaf(3), leaf(4)]))])))
                .unwrap(),
            move || Slow {
                started: started_tx,
                release: release_rx,
                calls: c,
            },
        );
        let tree = service.snapshot();
        let [window, list, other] = [2, 3, 4].map(|id| tree.index_for_id(&[42, id]).unwrap());
        service.invalidate(window, CaptureKind::Subtree);
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        {
            let mut s = service.shared.state.lock().unwrap();
            assert_eq!(s.capturing, Some(window));
            mark(&mut s, list, CaptureKind::Children);
            let name = Change::Region(CaptureKind::Properties);
            // 5 is new and being read; 6 never appears.
            assert!(!mark_element(&mut s, window, vec![42, 5], name));
            assert!(!mark_element(&mut s, window, vec![42, 6], name));
            assert!(!s.dirty.contains_key(&other));
        }
        release.send(()).unwrap();
        wait_clean(&service);
        let mut calls = calls.lock().unwrap().clone();
        assert_eq!(calls.remove(0), (2, CaptureKind::Subtree));
        calls.sort_unstable_by_key(|(id, _)| *id);
        assert_eq!(
            calls,
            [(3, CaptureKind::Children), (5, CaptureKind::Properties)]
        );
    }

    #[test]
    fn a_target_changed_during_its_capture_is_repaired_for_that_change_only() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, Some(vec![]))]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let window = service.snapshot().index_for_id(&[42, 2]).unwrap();
        let mut s = service.shared.state.lock().unwrap();
        mark(&mut s, window, CaptureKind::Subtree);
        s.capturing = Some(window);
        mark(&mut s, window, CaptureKind::Properties);
        let d = &s.dirty[&window];
        assert_eq!(d.kind, CaptureKind::Subtree);
        assert_eq!(d.again, Some(CaptureKind::Properties));
        mark(&mut s, window, CaptureKind::Children);
        fold_again(&mut s, window);
        assert_eq!(s.dirty[&window].kind, CaptureKind::Subtree);
        assert_eq!(s.dirty[&window].again, None);
        // Not reading anything: an uncached element is of no interest.
        s.capturing = None;
        mark_element(
            &mut s,
            window,
            vec![42, 9],
            Change::Region(CaptureKind::Properties),
        );
        assert!(s.uncached.is_empty());
    }

    /// Point publications and background commits build trees concurrently; neither
    /// may overwrite what the other published.
    #[test]
    fn concurrent_publications_are_never_lost() {
        let rows = |n| (100..100 + n).map(|i| obs(i, Some(vec![]))).collect();
        let live = obs(1, Some(vec![obs(2, Some(rows(400))), obs(3, Some(vec![]))]));
        let service =
            TreeService::with_capture(UITree::from_observation(live.clone()).unwrap(), || Exact {
                live,
                calls: Arc::default(),
            });
        let tree = service.snapshot();
        let busy = tree.index_for_id(&[42, 2]).unwrap();
        let desktop = tree.node(0).1.identity();
        let start = tree.revision();
        let stop = Arc::new(AtomicBool::new(false));
        let events = {
            let (service, stop) = (service.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    service.invalidate(busy, CaptureKind::Properties);
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        const PUBLICATIONS: i32 = 60;
        for i in 0..PUBLICATIONS {
            let patch = obs(3, Some(vec![obs(10_000 + i, Some(vec![]))]));
            let target = patch.children.as_ref().unwrap()[0].properties.identity();
            let epoch = service.point_capture_context().0;
            let deadline = Instant::now() + Duration::from_secs(5);
            let (_, index) = service
                .publish_point(&desktop, patch, &target, 456, epoch, deadline)
                .unwrap();
            thread::sleep(Duration::from_millis(5));
            let tree = service.snapshot();
            assert_eq!(
                tree.index_for_identity(&target),
                Some(index),
                "publication {i} was lost"
            );
            assert_eq!(tree.children(busy).len(), 400);
        }
        stop.store(true, Ordering::Relaxed);
        events.join().unwrap();
        wait_clean(&service);
        let background = service.revision() - start - PUBLICATIONS as u64;
        assert!(background > 3, "only {background} background commits");
    }

    #[test]
    fn building_does_not_hold_the_lock_and_restarts_when_overtaken() {
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![obs(2, None)]))).unwrap(),
            || Fake {
                calls: Arc::default(),
                delay: Duration::ZERO,
            },
        );
        let replace = |s: &mut State| s.tree = Arc::new((*s.tree).clone());
        // (publications by others, builds, whether the last one ran under the lock)
        for (overtaken, builds, locked) in [(0, 1, false), (1, 2, false), (9, 3, true)] {
            let runs = std::cell::Cell::new(0);
            let last_locked = std::cell::Cell::new(false);
            let (s, base, _) = build_unlocked(
                &service.shared,
                |_| Ok::<_, String>(()),
                |base, ()| {
                    runs.set(runs.get() + 1);
                    // The idle worker may hold the lock for a moment.
                    let free = (0..50).find_map(|_| {
                        let guard = service.shared.state.try_lock().ok();
                        if guard.is_none() {
                            thread::sleep(Duration::from_millis(2));
                        }
                        guard
                    });
                    match free {
                        Some(mut s) if runs.get() <= overtaken => replace(&mut s),
                        Some(_) => {}
                        None => last_locked.set(true),
                    }
                    Ok(std::ptr::from_ref(base))
                },
            )
            .unwrap();
            assert_eq!((runs.get(), last_locked.get()), (builds, locked));
            assert!(std::ptr::eq(base, Arc::as_ptr(&s.tree)));
        }
    }

    #[test]
    fn xpath_scope_planner_rejects_nonlocal_dependencies() {
        assert_eq!(
            absolute_window_prefix("/Pane/Window[@Name='App']//Button"),
            Some("/Pane/Window[@Name='App']".into())
        );
        for expr in [
            "//Window[@Name='App']//Button",
            "/Pane//Window/Button",
            "/Pane/Window/../Window",
            "/Pane/Window | //Button",
            "/Pane/Window[//Button]",
            "/Pane/Window[contains(@Name,'App')]",
            "/Pane/Window[@Name='a/b']",
        ] {
            assert!(absolute_window_prefix(expr).is_none(), "{expr}");
        }
    }
    #[test]
    fn absolute_query_captures_only_matching_window() {
        struct Recording(Arc<Mutex<Vec<Vec<i32>>>>);
        impl Capture for Recording {
            fn capture(
                &mut self,
                r: &CaptureRequest,
                _: &AtomicBool,
            ) -> Result<Observation, String> {
                let properties = r.target.clone().unwrap();
                self.0
                    .lock()
                    .unwrap()
                    .push(properties.get_runtime_id().to_vec());
                Ok(Observation {
                    gap: crate::MembershipGap::None,
                    properties,
                    children: Some(vec![]),
                })
            }
        }
        let mut a = obs(2, None);
        a.properties = SaveUIElement::fixture(2, "A", "Window");
        let mut b = obs(3, None);
        b.properties = SaveUIElement::fixture(3, "B", "Window");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recording = calls.clone();
        let service = TreeService::with_capture(
            UITree::from_observation(obs(1, Some(vec![a, b]))).unwrap(),
            move || Recording(recording),
        );
        service
            .ensure_query(
                "/Pane/Window[@Name='A']//Button",
                None,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![vec![42, 2]]);
        service
            .ensure_query(
                "/*/*[@NodeKey='42-2@0']//Button",
                None,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![42, 2]],
            "Generated point locators must not expand the query to unrelated windows"
        );
        assert!(!service.snapshot().coverage(2).unwrap().children_observed);
    }
}
