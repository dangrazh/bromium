//! Collecting an element's children while the provider's tree keeps changing.
//! Free of COM types so the recovery policy can be tested directly.
use crate::{MembershipGap, Observation};
use std::collections::HashMap;
use windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WalkError {
    /// The element no longer exists (or its provider can no longer serve it).
    Unavailable(String),
    /// Anything else, including deadlines and cancellation: abort the capture.
    Failed(String),
}
impl From<String> for WalkError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}
impl From<WalkError> for String {
    fn from(error: WalkError) -> Self {
        match error {
            WalkError::Unavailable(error) | WalkError::Failed(error) => error,
        }
    }
}

/// Names the failing call and code. Windows describes UIA_E_ELEMENTNOTAVAILABLE
/// with the text of an unrelated COM+ event error sharing its value, so the
/// system message is replaced for that code.
pub(super) fn provider_error(operation: &str, error: uiautomation::Error) -> WalkError {
    let code = error.code();
    if code == UIA_E_ELEMENTNOTAVAILABLE as i32 {
        WalkError::Unavailable(format!(
            "{operation} failed: element not available (0x{code:08X})"
        ))
    } else {
        WalkError::Failed(format!("{operation} failed: {error} (0x{code:08X})"))
    }
}

pub(super) struct Enumeration<E> {
    pub items: Vec<E>,
    /// Set when the list ended because an element became unavailable.
    pub broken: Option<String>,
}

#[derive(Debug)]
pub(super) struct Children {
    pub observations: Vec<Observation>,
    pub gap: MembershipGap,
    /// One error per element that could not be read, for diagnostics.
    pub omitted: Vec<String>,
}

/// Runtime ID and native handle, as reported by the provider.
type Key = (Vec<i32>, isize);

fn unique<T>(keys: impl Iterator<Item = (T, Option<Key>)>) -> HashMap<Key, T> {
    let mut found: HashMap<Key, Option<T>> = HashMap::new();
    for (item, key) in keys {
        if let Some(key) = key.filter(|(id, _)| !id.is_empty()) {
            found
                .entry(key)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(item));
        }
    }
    found
        .into_iter()
        .filter_map(|(key, item)| item.map(|item| (key, item)))
        .collect()
}

/// Enumerates and visits children. If one is unavailable, the children are
/// enumerated once more, which normally just confirms that it was removed.
/// Siblings already captured are reused when both lists identify them uniquely.
/// An element that is still listed but unavailable is skipped, never guessed.
///
/// Returns `Unavailable` only when `parent_alive` says the parent itself is gone.
pub(super) fn collect_children<E>(
    mut enumerate: impl FnMut() -> Result<Enumeration<E>, WalkError>,
    key: impl Fn(&E) -> Option<Key>,
    mut visit: impl FnMut(E) -> Result<Option<Observation>, WalkError>,
    parent_alive: impl FnOnce() -> Result<(), WalkError>,
) -> Result<Children, WalkError> {
    let first = enumerate()?;
    let mut changed = first.broken.is_some();
    let mut captured = Vec::new();
    for child in first.items {
        match visit(child) {
            Ok(observation) => captured.extend(observation),
            Err(WalkError::Unavailable(_)) => changed = true,
            Err(error) => return Err(error),
        }
    }
    if !changed {
        return Ok(Children {
            observations: captured,
            gap: MembershipGap::None,
            omitted: Vec::new(),
        });
    }

    let second = enumerate()?;
    let mut reusable = unique(captured.into_iter().map(|observation| {
        let properties = &observation.properties;
        let key = (
            properties.get_runtime_id().to_vec(),
            properties.get_handle(),
        );
        (observation, Some(key))
    }));
    let keys: Vec<_> = second.items.iter().map(&key).collect();
    let listed_once = unique(keys.iter().cloned().enumerate());
    let mut observations = Vec::new();
    let mut omitted = Vec::new();
    for (position, (child, key)) in second.items.into_iter().zip(keys).enumerate() {
        if let Some(key) = key
            && listed_once.get(&key) == Some(&position)
            && let Some(observation) = reusable.remove(&key)
        {
            observations.push(observation);
            continue;
        }
        match visit(child) {
            Ok(observation) => observations.extend(observation),
            Err(WalkError::Unavailable(error)) => omitted.push(error),
            Err(error) => return Err(error),
        }
    }
    let gap = if let Some(error) = second.broken {
        parent_alive()?;
        omitted.push(error);
        MembershipGap::Truncated
    } else if omitted.is_empty() {
        MembershipGap::None
    } else {
        MembershipGap::Skipped
    };
    Ok(Children {
        observations,
        gap,
        omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SaveUIElement;
    use std::cell::{Cell, RefCell};

    fn node(id: i32) -> Observation {
        Observation {
            properties: SaveUIElement::fixture(id, "Row", "DataItem"),
            children: Some(vec![]),
            gap: MembershipGap::None,
        }
    }
    fn gone() -> WalkError {
        WalkError::Unavailable("gone".into())
    }
    /// Runs the policy over scripted enumerations: (listed ids, breaks off).
    fn run(
        lists: &[(&[i32], bool)],
        dead: &[i32],
        parent_alive: bool,
    ) -> (Result<Children, WalkError>, Vec<i32>) {
        let pass = Cell::new(0);
        let visited = RefCell::new(Vec::new());
        let result = collect_children(
            || {
                let (ids, broken) = lists[pass.get()];
                pass.set(pass.get() + 1);
                Ok(Enumeration {
                    items: ids.to_vec(),
                    broken: broken.then(|| "broke off".to_owned()),
                })
            },
            |id| Some((vec![42, *id], 0)),
            |id| {
                visited.borrow_mut().push(id);
                if dead.contains(&id) {
                    Err(gone())
                } else {
                    Ok(Some(node(id)))
                }
            },
            || if parent_alive { Ok(()) } else { Err(gone()) },
        );
        assert_eq!(pass.get(), lists.len(), "unexpected number of enumerations");
        (result, visited.into_inner())
    }
    fn ids(children: &Children) -> Vec<i32> {
        children
            .observations
            .iter()
            .map(|o| o.properties.get_runtime_id()[1])
            .collect()
    }

    #[test]
    fn stable_children_are_enumerated_once() {
        let (result, visited) = run(&[(&[1, 2], false)], &[], true);
        let children = result.unwrap();
        assert_eq!(ids(&children), [1, 2]);
        assert_eq!(children.gap, MembershipGap::None);
        assert_eq!(visited, [1, 2]);
    }
    #[test]
    fn removed_child_is_confirmed_without_recapturing_siblings() {
        let (result, visited) = run(&[(&[1, 2, 3], false), (&[3, 1, 4], false)], &[2], true);
        let children = result.unwrap();
        assert_eq!(ids(&children), [3, 1, 4], "order follows the second list");
        assert_eq!(children.gap, MembershipGap::None);
        assert_eq!(visited, [1, 2, 3, 4]);
    }
    #[test]
    fn permanently_unavailable_child_is_skipped_and_reported() {
        let (result, visited) = run(&[(&[1, 2, 3], false), (&[1, 2, 3], false)], &[2], true);
        let children = result.unwrap();
        assert_eq!(ids(&children), [1, 3]);
        assert_eq!(children.gap, MembershipGap::Skipped);
        assert_eq!(children.omitted, ["gone"]);
        assert_eq!(visited, [1, 2, 3, 2]);
    }
    #[test]
    fn broken_sibling_chain_is_never_reported_as_complete() {
        let (result, _) = run(&[(&[1], true), (&[1, 2], true)], &[], true);
        let children = result.unwrap();
        assert_eq!(ids(&children), [1, 2]);
        assert_eq!(children.gap, MembershipGap::Truncated);
        let (result, _) = run(&[(&[1], true), (&[1, 2], false)], &[], true);
        assert_eq!(result.unwrap().gap, MembershipGap::None);
    }
    #[test]
    fn unavailable_parent_is_left_to_its_own_parent() {
        let (result, _) = run(&[(&[], true), (&[], true)], &[], false);
        assert_eq!(result.unwrap_err(), gone());
    }
    #[test]
    fn ambiguous_siblings_are_recaptured_instead_of_reused() {
        let (result, visited) = run(&[(&[1, 1, 2], false), (&[1, 1], false)], &[2], true);
        assert_eq!(ids(&result.unwrap()), [1, 1]);
        assert_eq!(visited, [1, 1, 2, 1, 1]);
        let (_, visited) = run(&[(&[1, 2], false), (&[1, 1], false)], &[2], true);
        assert_eq!(visited, [1, 2, 1, 1]);
    }
    #[test]
    fn other_errors_abort_without_retry() {
        let result = collect_children(
            || {
                Ok(Enumeration {
                    items: vec![1],
                    broken: None,
                })
            },
            |_| None,
            |_: i32| Err(WalkError::Failed("deadline".into())),
            || Ok(()),
        );
        assert_eq!(result.unwrap_err(), WalkError::Failed("deadline".into()));
    }
    #[test]
    fn only_the_uia_code_counts_as_unavailable() {
        let error = |code| {
            provider_error(
                "Call",
                windows::core::Error::from_hresult(windows::core::HRESULT(code)).into(),
            )
        };
        assert_eq!(
            error(0x80040201_u32 as i32),
            WalkError::Unavailable("Call failed: element not available (0x80040201)".into())
        );
        assert!(matches!(error(0x80004005_u32 as i32), WalkError::Failed(_)));
    }
}
