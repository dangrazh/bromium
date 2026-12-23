//! How much of the cached tree a desktop event can have made stale.
//! Decisions only: no locks, no provider calls.
#[cfg(test)]
use crate::Observation;
use crate::{ElementIdentity, SaveUIElement, UITree, capture::CaptureKind};
use std::collections::HashMap;
use uiautomation::types::StructureChangeType;
use winevent_monitor::{Event, NamedEvent};

/// Whether the cache holds anything below this node that can become stale.
pub(crate) fn tracked(tree: &UITree, index: usize) -> bool {
    tree.coverage(index).is_some_and(|c| c.children_observed) || !tree.children(index).is_empty()
}

/// Re-list children; an unread node has no list to correct, so it stays unread.
pub(crate) fn membership(tree: &UITree, index: usize) -> (usize, CaptureKind) {
    let kind = if tracked(tree, index) {
        CaptureKind::Children
    } else {
        CaptureKind::Observed
    };
    (index, kind)
}

/// Whether repairing an ancestor with `ancestor` also repairs a descendant.
pub(crate) fn covers(ancestor: CaptureKind, kind: CaptureKind, tracked: bool) -> bool {
    match ancestor {
        CaptureKind::Subtree => true,
        // An unread node is refreshed by its parent's walk, but not expanded.
        CaptureKind::Observed => {
            kind != CaptureKind::Subtree && (kind != CaptureKind::Children || tracked)
        }
        CaptureKind::Children | CaptureKind::Properties => false,
    }
}

/// One capture satisfying two requests for the same node.
pub(crate) fn combine(a: CaptureKind, b: CaptureKind, tracked: bool) -> CaptureKind {
    use CaptureKind::{Children, Observed};
    match (a, b) {
        // `Observed` does not enumerate an unread node; `Children` must.
        (Children, Observed) | (Observed, Children) if !tracked => Children,
        _ => a.max(b),
    }
}

/// The part of a region that has been read, for an `Observed` capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObservedScope {
    /// Everything below was read; keep it that way, new descendants included.
    All,
    /// Children are listed; only these are expanded. Others stay unread.
    Listed(HashMap<ChildKey, ObservedScope>),
}
/// Identity within one parent: the parent's own path is implied.
type ChildKey = (Vec<i32>, isize);
fn child_key(properties: &SaveUIElement) -> ChildKey {
    let ElementIdentity {
        runtime_id, handle, ..
    } = properties.identity();
    (runtime_id, handle)
}
impl ObservedScope {
    /// None when the node itself was never expanded.
    pub(crate) fn of(tree: &UITree, index: usize) -> Option<Self> {
        if !tracked(tree, index) {
            return None;
        }
        let mut complete = tree.coverage(index).is_some_and(|c| c.children_observed);
        let mut listed = HashMap::new();
        for &child in tree.children(index) {
            let scope = Self::of(tree, child);
            complete &= scope == Some(Self::All);
            if let Some(scope) = scope {
                // Indistinguishable siblings: expand each of them.
                listed
                    .entry(child_key(tree.node(child).1))
                    .and_modify(|s| *s = Self::All)
                    .or_insert(scope);
            }
        }
        Some(if complete {
            Self::All
        } else {
            Self::Listed(listed)
        })
    }
    pub(crate) fn child(&self, properties: &SaveUIElement) -> Option<&Self> {
        match self {
            Self::All => Some(self),
            Self::Listed(children) => children.get(&child_key(properties)),
        }
    }
    /// What an exact provider would return for this scope.
    #[cfg(test)]
    pub(crate) fn apply(scope: Option<&Self>, live: &Observation) -> Observation {
        Observation {
            properties: live.properties.clone(),
            children: scope.and(live.children.as_ref()).map(|children| {
                children
                    .iter()
                    .map(|c| Self::apply(scope.and_then(|s| s.child(&c.properties)), c))
                    .collect()
            }),
            gap: live.gap,
        }
    }
}
/// The cached node closest to the window that raised a native event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeSource {
    /// The window itself is cached.
    Cached(usize),
    /// Only its direct parent window is.
    Parent(usize),
    /// Only a more distant ancestor window is.
    Ancestor(usize),
    Unknown,
}

/// The region a native event makes stale, or None when cached data is unaffected.
/// `window_object` distinguishes the window itself from an object inside it.
pub(crate) fn native_change(
    tree: &UITree,
    event: Event,
    window_object: bool,
    source: NativeSource,
    visible: bool,
) -> Option<(usize, CaptureKind)> {
    use NamedEvent::*;
    let Event::Named(event) = event else {
        return None;
    };
    // Activation and values are not part of the cached model.
    if matches!(event, SystemForeground | ObjectValueChange) {
        return None;
    }
    let removal = matches!(event, ObjectDestroy | ObjectHide);
    // UIA does not expose hidden windows; becoming visible raises its own event.
    if !visible && !removal && !matches!(source, NativeSource::Cached(_)) {
        return None;
    }
    let (node, cached) = match source {
        NativeSource::Unknown => return Some((0, CaptureKind::Children)),
        NativeSource::Cached(node) => (node, true),
        NativeSource::Parent(node) | NativeSource::Ancestor(node) => (node, false),
    };
    if !window_object {
        // Something inside the window; the event does not say which UIA element.
        return Some((node, CaptureKind::Observed));
    }
    Some(match event {
        ObjectNameChange => (node, CaptureKind::Properties),
        ObjectReorder if cached => membership(tree, node),
        ObjectCreate | ObjectShow | ObjectDestroy | ObjectHide if cached => {
            (tree.get_tree().node(node).parent, CaptureKind::Children)
        }
        // These frameworks expose a child window directly below its parent window.
        // Elsewhere it may be hosted deeper, below elements without a window.
        ObjectCreate | ObjectShow | ObjectHide
            if matches!(source, NativeSource::Parent(_))
                && matches!(tree.node(node).1.get_framework_id(), "Win32" | "WinForm") =>
        {
            membership(tree, node)
        }
        _ => (node, CaptureKind::Observed),
    })
}

/// The region a UIA structure event makes stale, given its cached sender.
pub(crate) fn structure_change(
    tree: &UITree,
    sender: usize,
    change: StructureChangeType,
) -> (usize, CaptureKind) {
    match change {
        // The sender is the added child itself.
        StructureChangeType::ChildAdded if sender != 0 => {
            (tree.get_tree().node(sender).parent, CaptureKind::Children)
        }
        StructureChangeType::ChildrenInvalidated => (sender, CaptureKind::Observed),
        _ => membership(tree, sender),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MembershipGap;

    fn node(id: i32, framework: &str, children: Option<Vec<Observation>>) -> Observation {
        Observation {
            properties: SaveUIElement::fixture(id, "Node", "Pane").with_framework(framework),
            children,
            gap: MembershipGap::None,
        }
    }
    /// 1 desktop > 2 Win32 (fully read) > 3; 4 XAML > 5 (unread), 6 > 7 (unread); 8 unread
    fn tree() -> UITree {
        UITree::from_observation(node(
            1,
            "",
            Some(vec![
                node(2, "Win32", Some(vec![node(3, "Win32", Some(vec![]))])),
                node(
                    4,
                    "XAML",
                    Some(vec![
                        node(5, "XAML", None),
                        node(6, "XAML", Some(vec![node(7, "XAML", None)])),
                    ]),
                ),
                node(8, "Win32", None),
            ]),
        ))
        .unwrap()
    }
    fn at(tree: &UITree, id: i32) -> usize {
        tree.index_for_id(&[42, id]).unwrap()
    }

    #[test]
    fn observed_scope_follows_what_was_read() {
        let tree = tree();
        assert_eq!(ObservedScope::of(&tree, at(&tree, 8)), None);
        assert_eq!(
            ObservedScope::of(&tree, at(&tree, 2)),
            Some(ObservedScope::All)
        );
        let scope = ObservedScope::of(&tree, at(&tree, 4)).unwrap();
        let grown = |id| node(id, "XAML", Some(vec![node(id * 10, "XAML", Some(vec![]))]));
        let live = node(4, "XAML", Some(vec![grown(5), grown(6), grown(9)]));
        let seen = ObservedScope::apply(Some(&scope), &live);
        let seen = seen.children.unwrap();
        assert!(seen[0].children.is_none(), "unread stays unread");
        assert_eq!(seen[1].children.as_ref().unwrap().len(), 1);
        assert!(
            seen[2].children.is_none(),
            "new content of a partly read region stays unread"
        );
        let all = ObservedScope::apply(Some(&ObservedScope::All), &live);
        assert!(all.children.unwrap()[2].children.is_some());
    }

    #[test]
    fn a_repair_only_covers_what_it_reads() {
        use CaptureKind::*;
        for kind in [Properties, Children, Observed, Subtree] {
            assert!(covers(Subtree, kind, false));
            assert!(!covers(Children, kind, true));
        }
        assert!(covers(Observed, Children, true));
        assert!(!covers(Observed, Children, false));
        assert!(!covers(Observed, Subtree, true));
        assert_eq!(combine(Observed, Children, false), Children);
        assert_eq!(combine(Observed, Children, true), Observed);
        assert_eq!(combine(Observed, Subtree, false), Subtree);
    }

    #[test]
    fn native_events_map_to_the_smallest_affected_region() {
        use CaptureKind::*;
        use NamedEvent::*;
        use NativeSource::*;
        let tree = tree();
        let [win32, button, xaml, unread] = [2, 3, 4, 8].map(|id| at(&tree, id));
        let change = |event, window_object, source, visible| {
            native_change(&tree, Event::Named(event), window_object, source, visible)
        };
        // Not part of the model, or not visible to UIA.
        assert_eq!(change(SystemForeground, true, Cached(win32), true), None);
        assert_eq!(change(ObjectValueChange, false, Cached(win32), true), None);
        assert_eq!(change(ObjectCreate, true, Parent(win32), false), None);
        assert_eq!(change(ObjectLocationChange, true, Unknown, false), None);
        // Membership.
        let desktop = Some((0, Children));
        assert_eq!(change(ObjectShow, true, Unknown, true), desktop);
        assert_eq!(change(ObjectDestroy, true, Unknown, false), desktop);
        assert_eq!(change(ObjectDestroy, true, Cached(win32), false), desktop);
        let in_win32 = Some((win32, Children));
        assert_eq!(change(ObjectHide, true, Cached(button), false), in_win32);
        assert_eq!(change(ObjectShow, true, Parent(win32), true), in_win32);
        assert_eq!(change(ObjectReorder, true, Cached(win32), true), in_win32);
        // The position in the UIA tree is unknown.
        let below = |node| Some((node, Observed));
        assert_eq!(
            change(ObjectShow, true, Ancestor(win32), true),
            below(win32)
        );
        assert_eq!(change(ObjectShow, true, Parent(xaml), true), below(xaml));
        assert_eq!(
            change(ObjectShow, true, Parent(unread), true),
            below(unread)
        );
        assert_eq!(
            change(ObjectNameChange, false, Cached(button), true),
            below(button)
        );
        // The window itself.
        assert_eq!(
            change(ObjectNameChange, true, Cached(button), true),
            Some((button, Properties))
        );
        assert_eq!(
            change(ObjectLocationChange, true, Cached(button), true),
            below(button)
        );
    }

    #[test]
    fn structure_events_relist_the_changed_parent() {
        use CaptureKind::*;
        let tree = tree();
        let [window, button, unread] = [2, 3, 8].map(|id| at(&tree, id));
        let change = |sender, kind| structure_change(&tree, sender, kind);
        assert_eq!(
            change(button, StructureChangeType::ChildAdded),
            (window, Children)
        );
        for kind in [
            StructureChangeType::ChildRemoved,
            StructureChangeType::ChildrenBulkAdded,
            StructureChangeType::ChildrenBulkRemoved,
            StructureChangeType::ChildrenReordered,
        ] {
            assert_eq!(change(window, kind), (window, Children));
            assert_eq!(change(unread, kind), (unread, Observed));
        }
        assert_eq!(
            change(window, StructureChangeType::ChildrenInvalidated),
            (window, Observed)
        );
    }
}
