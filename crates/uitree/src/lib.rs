pub type UIHashMap<K, V, S = std::hash::RandomState> = std::collections::HashMap<K, V, S>;

mod error;
pub use error::UITreeError;

mod tree_map;
use tree_map::UITreeMap;

mod save_ui_element;
pub use save_ui_element::{ElementIdentity, SaveUIElement};
/// Backward-compatible alias for the canonical `SaveUIElement` type.
pub type SaveUIElementXML = SaveUIElement;

mod common_types;
pub use common_types::UIElementInTree;
/// Backward-compatible alias — all three tree walkers now share one `UIElementInTree`.
pub type UIElementInTreeXML = UIElementInTree;
/// Backward-compatible alias — all three tree walkers now share one `UIElementInTree`.
pub type UIElementInTreeIter = UIElementInTree;

pub mod capture;
mod event_handler;
mod event_scope;
mod service;
pub use service::{StaleTree, TreeService, WeakTreeService};
mod reconcile;
pub use capture::scan::{DesktopScan, scan_desktop};
pub use reconcile::{Absence, CacheState, Reconciliation, reconcile};
mod point;
pub use point::{
    PointHit, PointRoute, cached_region, element_at_point, resolve_point,
    resolve_point_with_fallback, resolve_point_with_xaml_overlays, window_at_point,
};

mod uiexplore_xml;
pub use uiexplore_xml::{
    Coverage, MembershipGap, Observation, UITree, get_all_elements_par_xml, get_all_elements_xml,
};

/// Deprecated: use `UITree` directly.
pub type UITreeXML = UITree;
