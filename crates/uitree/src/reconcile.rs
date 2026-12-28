//! Compares a desktop scan with the tree a `TreeService` works from: which
//! elements are on the desktop but not in the cache, and does the cache know?
use crate::{
    DesktopScan, SaveUIElement, TreeService, UITree,
    capture::{CaptureKind, CaptureRequest, resolve_live, scan::describe},
    event_scope,
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

/// One moment of a live tree.
#[derive(Clone, Debug)]
pub struct CacheState {
    pub(crate) tree: Arc<UITree>,
    /// Regions waiting for a repair, with the number of failures and last error.
    pub(crate) outdated: HashMap<usize, (CaptureKind, Option<(u32, String)>)>,
}

/// Why an element is absent from the cache, most interesting first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Absence {
    /// The cache takes the area for complete and up to date.
    Missing,
    /// The cache knows that the area is outdated.
    Pending,
    /// The area has not been read, or not completely.
    Unread,
    /// The desktop changed around the time of the scan.
    Changed,
}
impl Absence {
    const ALL: [Self; 4] = [Self::Missing, Self::Pending, Self::Unread, Self::Changed];
    fn title(self) -> &'static str {
        match self {
            Self::Missing => "MISSING",
            Self::Pending => "UPDATE PENDING",
            Self::Unread => "NOT READ YET",
            Self::Changed => "CHANGED DURING THE SCAN",
        }
    }
    fn explanation(self) -> &'static str {
        match self {
            Self::Missing => {
                "Bromium considers this area complete and up to date, but does not have the element."
            }
            Self::Pending => {
                "Bromium knows that this area is outdated. A query waits for the update."
            }
            Self::Unread => {
                "Bromium has not (completely) read this area. Normal: it reads a window when a query needs it."
            }
            Self::Changed => "The element was removed or could not be found again after the scan.",
        }
    }
}

/// An absent element, together with everything below it that is absent as well.
#[derive(Clone, Debug)]
struct Group {
    /// Scan node; `nodes` starts with it.
    root: usize,
    nodes: Vec<usize>,
    absence: Absence,
    detail: String,
}

#[derive(Clone, Debug)]
pub struct Reconciliation {
    groups: Vec<Group>,
    /// Cached, but below a different parent: scan node and cached index.
    moved: Vec<(usize, usize)>,
    cache: CacheState,
}

impl Reconciliation {
    pub fn count(&self, absence: Absence) -> usize {
        self.groups
            .iter()
            .filter(|g| g.absence == absence)
            .map(|g| g.nodes.len())
            .sum()
    }
    /// Every scanned element that is not in the cache, for whatever reason.
    pub fn absent_count(&self) -> usize {
        self.groups.iter().map(|g| g.nodes.len()).sum()
    }
    pub fn write_report(&self, scan: &DesktopScan, out: &mut impl Write) -> io::Result<()> {
        let tree = &self.cache.tree;
        writeln!(
            out,
            "Cached elements: {} (revision {}, {} areas waiting for an update)",
            tree.get_elements().len(),
            tree.revision(),
            self.cache.outdated.len()
        )?;
        writeln!(out, "Not in the cached tree: {}", self.absent_count())?;
        for absence in Absence::ALL {
            writeln!(
                out,
                "  {:>7}  {}: {}",
                self.count(absence),
                absence.title(),
                absence.explanation()
            )?;
        }
        writeln!(
            out,
            "Cached under a different parent (not counted above): {}",
            self.moved.len()
        )?;
        for absence in Absence::ALL {
            let groups = self.groups.iter().filter(|g| g.absence == absence);
            for (number, group) in groups.enumerate() {
                if number == 0 {
                    writeln!(out, "\n--- {} ---", absence.title())?;
                }
                writeln!(out, "\n[{}] {} element(s)", number + 1, group.nodes.len())?;
                let path = scan.path(group.root);
                writeln!(out, "  in:     {}", location(scan, &path[..path.len() - 1]))?;
                writeln!(out, "  reason: {}", group.detail)?;
                let base = path.len();
                for &node in &group.nodes {
                    let depth = scan.path(node).len() - base;
                    writeln!(out, "    {:w$}{}", "", scan.line(node), w = depth * 2)?;
                }
            }
        }
        if !self.moved.is_empty() {
            writeln!(out, "\n--- CACHED UNDER A DIFFERENT PARENT ---")?;
        }
        for &(node, cached) in &self.moved {
            let path = scan.path(node);
            let parent = tree.get_tree().node(cached).parent;
            writeln!(out, "\n  {}", scan.line(node))?;
            writeln!(
                out,
                "    on the desktop: {}",
                location(scan, &path[..path.len() - 1])
            )?;
            writeln!(out, "    in the cache:   {}", describe(tree.node(parent).1))?;
        }
        Ok(())
    }
}

fn location(scan: &DesktopScan, path: &[usize]) -> String {
    let short = |&node: &usize| {
        scan.node(node).properties.as_ref().map_or_else(
            || "(unreadable)".to_owned(),
            |p| match (p.get_name(), p.get_automation_id()) {
                ("", "") => p.get_control_type().to_owned(),
                ("", id) => format!("{} automation_id={id:?}", p.get_control_type()),
                (name, _) => format!("{} {name:?}", p.get_control_type()),
            },
        )
    };
    path.iter().map(short).collect::<Vec<_>>().join(" > ")
}

fn same_id(a: &SaveUIElement, b: &SaveUIElement) -> bool {
    a.get_runtime_id() == b.get_runtime_id() && a.get_handle() == b.get_handle()
}
fn looks_alike(a: &SaveUIElement, b: &SaveUIElement) -> bool {
    a.get_name() == b.get_name()
        && a.get_control_type() == b.get_control_type()
        && a.get_automation_id() == b.get_automation_id()
        && a.get_classname() == b.get_classname()
}
fn occurrences(tree: &UITree, p: &SaveUIElement) -> Vec<usize> {
    if p.get_runtime_id().is_empty() {
        return vec![];
    }
    let mut indices = tree.indices_for_id(p.get_runtime_id());
    indices.retain(|&index| same_id(tree.node(index).1, p));
    indices
}

/// Compare without any provider call. `before` is the cache before the scan.
fn compare(scan: &DesktopScan, before: &UITree, cache: CacheState) -> Reconciliation {
    let tree = Arc::clone(&cache.tree);
    let mut used = HashSet::from([0]);
    // Pass 1: the same element below the same parent.
    let mut absent = Vec::new();
    let mut matched = vec![(0, 0)];
    pair_children(scan, &tree, &mut matched, &mut used, &mut absent);
    // Pass 2: what is left may be cached elsewhere. Its children then match there.
    let mut moved = Vec::new();
    let mut groups = Vec::new();
    while let Some((root, parent)) = absent.pop() {
        let mut nodes = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let Some(p) = &scan.node(node).properties else {
                continue;
            };
            let mut elsewhere = occurrences(&tree, p);
            elsewhere.retain(|index| !used.contains(index));
            if let [index] = elsewhere[..] {
                used.insert(index);
                moved.push((node, index));
                matched.push((node, index));
                pair_children(scan, &tree, &mut matched, &mut used, &mut absent);
            } else {
                nodes.push(node);
                stack.extend(scan.node(node).children.iter().rev());
            }
        }
        // The rest of the group may still be absent when its root was only moved.
        if let Some(&first) = nodes.first() {
            let (absence, detail) = explain(scan, before, &cache, first, parent, &used);
            groups.push(Group {
                root: first,
                nodes,
                absence,
                detail,
            });
        }
    }
    let position: HashMap<_, _> = scan
        .preorder()
        .enumerate()
        .map(|(position, (node, _))| (node, position))
        .collect();
    groups.sort_by_key(|g| (g.absence, position[&g.root]));
    moved.sort_by_key(|(node, _)| position[node]);
    Reconciliation {
        groups,
        moved,
        cache,
    }
}

/// Pairs the children of every matched pair, and theirs in turn. Unpaired ones
/// go to `absent` with their cached parent.
fn pair_children(
    scan: &DesktopScan,
    tree: &UITree,
    matched: &mut Vec<(usize, usize)>,
    used: &mut HashSet<usize>,
    absent: &mut Vec<(usize, usize)>,
) {
    type Key<'a> = (&'a [i32], isize);
    fn key(p: &SaveUIElement) -> Key<'_> {
        (p.get_runtime_id(), p.get_handle())
    }
    while let Some((node, index)) = matched.pop() {
        let mut candidates: HashMap<Key<'_>, Vec<usize>> = HashMap::new();
        for &child in tree.children(index) {
            if !used.contains(&child) {
                let properties = tree.node(child).1;
                candidates.entry(key(properties)).or_default().push(child);
            }
        }
        // Several children can share an ID or have none: pair those that look
        // alike first, so that a changed name does not take another's partner.
        let mut unpaired = Vec::new();
        for alike in [true, false] {
            let children = if alike {
                scan.node(node).children.clone()
            } else {
                std::mem::take(&mut unpaired)
            };
            for child in children {
                // Unreadable: nothing to compare.
                let Some(p) = &scan.node(child).properties else {
                    continue;
                };
                let found = candidates.get_mut(&key(p)).and_then(|list| {
                    let position = list.iter().position(|&c| {
                        let cached = tree.node(c).1;
                        if alike {
                            looks_alike(cached, p)
                        } else {
                            // Without any ID, at least the type must agree.
                            !p.get_runtime_id().is_empty()
                                || cached.get_control_type() == p.get_control_type()
                        }
                    })?;
                    Some(list.remove(position))
                });
                match found {
                    Some(cached) => {
                        used.insert(cached);
                        matched.push((child, cached));
                    }
                    None if alike => unpaired.push(child),
                    None => absent.push((child, index)),
                }
            }
        }
    }
}

fn explain(
    scan: &DesktopScan,
    before: &UITree,
    cache: &CacheState,
    node: usize,
    parent: usize,
    used: &HashSet<usize>,
) -> (Absence, String) {
    let tree = &cache.tree;
    let properties = scan.node(node).properties.as_ref();
    if properties.is_some_and(|p| !occurrences(before, p).is_empty()) {
        return (
            Absence::Changed,
            "it was cached before the scan and has been removed since".into(),
        );
    }
    // A pending repair of the parent, or of an ancestor that includes the parent.
    let mut region = parent;
    loop {
        if let Some((kind, failure)) = cache.outdated.get(&region) {
            let tracked = event_scope::tracked(tree, parent);
            let covered = if region == parent {
                match kind {
                    CaptureKind::Properties => false,
                    CaptureKind::Observed => tracked,
                    CaptureKind::Children | CaptureKind::Subtree => true,
                }
            } else {
                event_scope::covers(*kind, CaptureKind::Children, tracked)
            };
            if covered {
                let detail = match failure {
                    Some((count, error)) => {
                        format!("the update failed {count} time(s) in a row, last with {error:?}")
                    }
                    None => "an update is waiting or running".into(),
                };
                return (Absence::Pending, detail);
            }
        }
        if region == 0 {
            break;
        }
        region = tree.get_tree().node(region).parent;
    }
    let coverage = tree.coverage(parent);
    if !coverage.is_some_and(|c| c.children_observed) {
        let detail = if tree.children(parent).is_empty() {
            "the contents of the parent have not been read"
        } else {
            "only some children of the parent have been read"
        };
        return (Absence::Unread, detail.into());
    }
    if tree.has_partial_membership(parent) {
        return (
            Absence::Unread,
            "the application did not deliver all children of the parent when it was read".into(),
        );
    }
    let mut detail = match coverage.and_then(|c| c.children_observed_at) {
        Some(at) => format!(
            "the children of the parent were last read {:.1} s before this comparison",
            at.elapsed().as_secs_f32()
        ),
        None => "the parent's children are marked as read".into(),
    };
    let alike = properties.and_then(|p| {
        let named = !p.get_name().is_empty() || !p.get_automation_id().is_empty();
        tree.children(parent)
            .iter()
            .find(|&&c| named && !used.contains(&c) && looks_alike(tree.node(c).1, p))
    });
    if let Some(&alike) = alike {
        let id = bromium_common::format_runtime_id(tree.node(alike).1.get_runtime_id());
        detail.push_str(&format!(
            "; an element that looks the same is cached with runtime_id={id}"
        ));
    }
    (Absence::Missing, detail)
}

/// Pending events are normally handled well within this time.
const SETTLE_ATTEMPTS: usize = 4;
const SETTLE_PAUSE: Duration = Duration::from_millis(400);
const CONFIRM_BUDGET: Duration = Duration::from_secs(5);

/// Compares a finished scan with a live tree. `before` was taken before the scan.
/// Only reads the tree. An element counts as `Missing` only if it is still absent
/// after a short wait, and can still be found on the desktop.
pub fn reconcile(scan: &DesktopScan, before: &CacheState, service: &TreeService) -> Reconciliation {
    let mut result = compare(scan, &before.tree, service.cache_state());
    for _ in 1..SETTLE_ATTEMPTS {
        if result.count(Absence::Missing) == 0 {
            return result;
        }
        thread::sleep(SETTLE_PAUSE);
        result = compare(scan, &before.tree, service.cache_state());
    }
    confirm(scan, &mut result, resolve_live_on_desktop);
    result
}

fn resolve_live_on_desktop(request: &CaptureRequest) -> Result<(), String> {
    resolve_live(request).map(drop)
}

/// Looks for missing elements once more: many are short-lived, like tooltips.
fn confirm(
    scan: &DesktopScan,
    result: &mut Reconciliation,
    find: impl Fn(&CaptureRequest) -> Result<(), String> + Send + 'static,
) {
    let deadline = Instant::now() + CONFIRM_BUDGET;
    let mut requests = Vec::new();
    for (position, group) in result.groups.iter().enumerate() {
        if group.absence == Absence::Missing
            && let Some(request) = live_request(scan, group.root, deadline)
        {
            requests.push((position, request));
        }
    }
    // A hanging application must not hold up the caller.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (position, request) in requests {
            if Instant::now() >= deadline || tx.send((position, find(&request))).is_err() {
                return;
            }
        }
    });
    let mut checked = HashMap::new();
    while let Ok((position, found)) =
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        checked.insert(position, found);
    }
    for (position, group) in result.groups.iter_mut().enumerate() {
        if group.absence != Absence::Missing {
            continue;
        }
        match checked.remove(&position) {
            Some(Ok(())) => group
                .detail
                .push_str("; found again on the desktop afterwards"),
            Some(Err(error)) => {
                group.absence = Absence::Changed;
                group.detail = format!("could not be found again after the scan: {error:?}");
            }
            None => group
                .detail
                .push_str("; not checked again (no unique ID, or not enough time)"),
        }
    }
    result.groups.sort_by_key(|g| g.absence);
}

fn live_request(scan: &DesktopScan, node: usize, deadline: Instant) -> Option<CaptureRequest> {
    let target = scan.node(node).properties.clone()?;
    let identity = target.identity();
    if !identity.is_resolvable() {
        return None;
    }
    let properties: Vec<_> = scan
        .path(node)
        .into_iter()
        .map(|n| scan.node(n).properties.as_ref())
        .collect::<Option<_>>()?;
    let mut path: Vec<_> = properties.iter().map(|p| p.identity()).collect();
    // The desktop is part of the path only where it anchors the target.
    if identity.native_anchor() != path.first() {
        path.remove(0);
    }
    Some(CaptureRequest {
        window_handle: properties.get(1)?.get_handle(),
        target: Some(target),
        path,
        kind: CaptureKind::Properties,
        observed: None,
        deadline,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MembershipGap, Observation};

    fn el(id: i32, name: &str, children: Option<Vec<Observation>>) -> Observation {
        Observation {
            properties: SaveUIElement::fixture(id, name, "Pane"),
            children,
            gap: MembershipGap::None,
        }
    }
    fn anonymous(name: &str) -> Observation {
        let mut o = el(0, name, Some(vec![]));
        o.properties = o.properties.without_provider_identity();
        o
    }
    fn state(o: Observation) -> CacheState {
        CacheState {
            tree: Arc::new(UITree::from_observation(o).unwrap()),
            outdated: HashMap::new(),
        }
    }
    fn index(c: &CacheState, id: i32) -> usize {
        c.tree.index_for_id(&[42, id]).unwrap()
    }
    /// (name of the group's root, reason, number of elements)
    fn groups(scan: &DesktopScan, r: &Reconciliation) -> Vec<(String, Absence, usize)> {
        let name = |n: usize| {
            scan.node(n)
                .properties
                .as_ref()
                .unwrap()
                .get_name()
                .to_owned()
        };
        r.groups
            .iter()
            .map(|g| (name(g.root), g.absence, g.nodes.len()))
            .collect()
    }
    fn report(scan: &DesktopScan, r: &Reconciliation) -> String {
        let mut out = Vec::new();
        r.write_report(scan, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }
    fn leaf(id: i32, name: &str) -> Observation {
        el(id, name, Some(vec![]))
    }

    #[test]
    fn an_identical_cache_has_nothing_absent() {
        let live = el(
            1,
            "Desktop",
            Some(vec![el(
                2,
                "App",
                Some(vec![leaf(3, "A"), anonymous("x"), anonymous("x")]),
            )]),
        );
        let scan = DesktopScan::from_observation(&live);
        let cache = state(live);
        let r = compare(&scan, &cache.tree, cache.clone());
        assert_eq!(r.absent_count(), 0);
        assert!(r.moved.is_empty());
        assert!(scan.is_complete());
        assert_eq!((scan.element_count(), scan.window_count()), (5, 1));
    }

    #[test]
    fn absences_are_told_apart_by_what_the_cache_knows() {
        let window = |id, name: &str, children| el(id, name, children);
        let new = |id, name: &str| el(id, name, Some(vec![leaf(id + 1, "below")]));
        let live = el(
            1,
            "Desktop",
            Some(vec![
                window(10, "Unread", Some(vec![new(11, "unread")])),
                window(20, "Pending", Some(vec![new(21, "pending")])),
                window(30, "Current", Some(vec![new(31, "missing")])),
                window(40, "Shrinking", Some(vec![new(41, "changed")])),
            ]),
        );
        let scan = DesktopScan::from_observation(&live);
        let cached = |shrinking| {
            el(
                1,
                "Desktop",
                Some(vec![
                    window(10, "Unread", None),
                    window(20, "Pending", Some(vec![])),
                    window(30, "Current", Some(vec![])),
                    window(40, "Shrinking", Some(shrinking)),
                ]),
            )
        };
        let before = state(cached(vec![new(41, "changed")]));
        let mut cache = state(cached(vec![]));
        let failure = Some((3, "provider says no".to_owned()));
        let pending = index(&cache, 20);
        cache
            .outdated
            .insert(pending, (CaptureKind::Children, failure));
        // Names only: does not explain the missing child.
        let current = index(&cache, 30);
        cache
            .outdated
            .insert(current, (CaptureKind::Properties, None));
        let r = compare(&scan, &before.tree, cache);
        assert_eq!(
            groups(&scan, &r),
            [
                ("missing".into(), Absence::Missing, 2),
                ("pending".into(), Absence::Pending, 2),
                ("unread".into(), Absence::Unread, 2),
                ("changed".into(), Absence::Changed, 2),
            ]
        );
        assert_eq!(r.absent_count(), 8);
        let text = report(&scan, &r);
        assert!(text.contains("failed 3 time(s) in a row, last with \"provider says no\""));
        assert!(text.contains("in:     Pane \"Desktop\" > Pane \"Current\"\n"));
        assert!(text.contains("\n    Pane name=\"missing\""));
        assert!(text.contains("\n      Pane name=\"below\""));
    }

    #[test]
    fn a_pending_window_repair_explains_deeper_absences() {
        let app = |rows| {
            el(
                1,
                "Desktop",
                Some(vec![el(2, "App", Some(vec![el(3, "List", Some(rows))]))]),
            )
        };
        let scan = DesktopScan::from_observation(&app(vec![leaf(4, "row")]));
        for (kind, expected) in [
            (CaptureKind::Observed, Absence::Pending),
            (CaptureKind::Subtree, Absence::Pending),
            // Lists the window's own children only.
            (CaptureKind::Children, Absence::Missing),
        ] {
            let mut cache = state(app(vec![]));
            let window = index(&cache, 2);
            cache.outdated.insert(window, (kind, None));
            let r = compare(&scan, &UITree::empty(), cache);
            assert_eq!(groups(&scan, &r), [("row".into(), expected, 1)], "{kind:?}");
        }
    }

    #[test]
    fn elements_without_an_id_are_counted_not_confused() {
        let app = |items| el(1, "Desktop", Some(vec![el(2, "App", Some(items))]));
        let scan = DesktopScan::from_observation(&app(vec![
            anonymous("renamed"),
            anonymous("b"),
            anonymous("extra"),
        ]));
        let cache = state(app(vec![anonymous("b"), anonymous("old name")]));
        let r = compare(&scan, &UITree::empty(), cache);
        assert_eq!(groups(&scan, &r), [("extra".into(), Absence::Missing, 1)]);
    }

    #[test]
    fn a_moved_element_is_not_absent_but_its_new_children_are() {
        let scan = DesktopScan::from_observation(&el(
            1,
            "Desktop",
            Some(vec![
                el(2, "Old", Some(vec![])),
                el(
                    3,
                    "New",
                    Some(vec![el(4, "panel", Some(vec![leaf(5, "a"), leaf(6, "b")]))]),
                ),
            ]),
        ));
        let cache = state(el(
            1,
            "Desktop",
            Some(vec![
                el(
                    2,
                    "Old",
                    Some(vec![el(4, "panel", Some(vec![leaf(5, "a")]))]),
                ),
                el(3, "New", Some(vec![])),
            ]),
        ));
        let r = compare(&scan, &UITree::empty(), cache);
        assert_eq!(r.moved.len(), 1);
        assert_eq!(groups(&scan, &r), [("b".into(), Absence::Missing, 1)]);
        assert!(report(&scan, &r).contains("in the cache:   Pane name=\"Old\""));
    }

    #[test]
    fn a_replaced_runtime_id_is_pointed_out() {
        let app = |id| el(1, "Desktop", Some(vec![leaf(id, "Save")]));
        let scan = DesktopScan::from_observation(&app(8));
        let r = compare(&scan, &UITree::empty(), state(app(7)));
        assert_eq!(groups(&scan, &r), [("Save".into(), Absence::Missing, 1)]);
        assert!(
            r.groups[0]
                .detail
                .contains("looks the same is cached with runtime_id=42-7")
        );
    }

    #[test]
    fn only_elements_found_again_stay_missing() {
        let scan = DesktopScan::from_observation(&el(
            1,
            "Desktop",
            Some(vec![el(
                2,
                "App",
                Some(vec![
                    leaf(3, "stays"),
                    leaf(4, "tooltip"),
                    anonymous("no id"),
                ]),
            )]),
        ));
        let cache = state(el(1, "Desktop", Some(vec![el(2, "App", Some(vec![]))])));
        let mut r = compare(&scan, &UITree::empty(), cache);
        assert_eq!(r.count(Absence::Missing), 3);
        confirm(&scan, &mut r, |request| {
            match request.target.as_ref().unwrap().get_name() {
                "stays" => Ok(()),
                "tooltip" => Err("gone".into()),
                other => panic!("must not be looked up: {other}"),
            }
        });
        assert_eq!(
            groups(&scan, &r),
            [
                ("stays".into(), Absence::Missing, 1),
                ("no id".into(), Absence::Missing, 1),
                ("tooltip".into(), Absence::Changed, 1),
            ]
        );
    }

    #[test]
    fn an_unstarted_cache_has_read_nothing() {
        let scan = DesktopScan::from_observation(&el(1, "Desktop", Some(vec![leaf(2, "App")])));
        let empty = CacheState {
            tree: Arc::new(UITree::empty()),
            outdated: HashMap::new(),
        };
        let r = compare(&scan, &empty.tree, empty.clone());
        assert_eq!(groups(&scan, &r), [("App".into(), Absence::Unread, 1)]);
    }
}
