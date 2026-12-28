//! Bounded-scope acquisition. COM objects stay on the capture worker.
pub use crate::event_scope::ObservedScope;
use crate::{ElementIdentity, MembershipGap, Observation, SaveUIElement, UITree, UITreeError};
#[path = "capture_children.rs"]
mod membership;
#[path = "capture_probe.rs"]
mod probe;
#[path = "desktop_scan.rs"]
pub(crate) mod scan;
use membership::{Enumeration, WalkError, collect_children, provider_error};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uiautomation::{
    UIAutomation, UIElement,
    core::UICacheRequest,
    types::{Handle, TreeScope, UIProperty},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaptureKind {
    Properties,
    Children,
    /// Refresh what has already been read (`CaptureRequest::observed`), at any
    /// depth, without reading more. For events, which nobody is waiting for.
    Observed,
    /// Everything below the target.
    Subtree,
}

#[derive(Clone, Debug)]
pub struct CaptureRequest {
    pub target: Option<SaveUIElement>,
    /// Path from the owning window to the target, for bounded re-resolution.
    pub path: Vec<ElementIdentity>,
    pub window_handle: isize,
    pub kind: CaptureKind,
    /// Set for `CaptureKind::Observed`; None if the target was never expanded.
    pub observed: Option<ObservedScope>,
    pub deadline: Instant,
}

/// How far a walk descends below one element.
#[derive(Clone, Copy)]
enum Reach<'a> {
    Levels(usize),
    Observed(Option<&'a ObservedScope>),
    /// A child of an observed element, not yet matched to its own scope.
    ChildOf(&'a ObservedScope),
}

pub trait Capture {
    fn capture(
        &mut self,
        request: &CaptureRequest,
        cancel: &AtomicBool,
    ) -> Result<Observation, String>;
}

#[derive(Default)]
pub struct UiaCapture {
    automation: Option<UIAutomation>,
    elements: HashMap<ElementIdentity, UIElement>,
    excluded_process: Option<u32>,
    probe: probe::Collisions<UIElement>,
    diagnostic_ancestry: Vec<String>,
    point_evidence: Option<PointEvidence>,
    /// Per-capture totals for the `tree_capture` record.
    skipped: usize,
    truncated: usize,
}

/// Existing capture reads retained only for the current point-parent enumeration.
/// No extra provider reads; discarded silently when the spine joins successfully.
#[derive(Default)]
pub(crate) struct PointEvidence {
    pub records: Vec<String>,
    pub omitted: usize,
}
impl PointEvidence {
    fn record(&mut self, entry: impl FnOnce() -> String) {
        if self.records.len() < 128 {
            self.records.push(entry());
        } else {
            self.omitted += 1;
        }
    }
}

#[cfg(test)]
mod point_evidence_tests {
    use super::PointEvidence;
    #[test]
    fn evidence_is_bounded_and_does_not_format_omitted_records() {
        let mut evidence = PointEvidence::default();
        for _ in 0..128 {
            evidence.record(|| "captured".into());
        }
        evidence.record(|| panic!("must not format omitted record"));
        assert_eq!(evidence.records.len(), 128);
        assert_eq!(evidence.omitted, 1);
    }
}

impl UiaCapture {
    pub(crate) fn begin_point_evidence(&mut self) {
        self.point_evidence = log::log_enabled!(log::Level::Debug).then(PointEvidence::default);
    }
    pub(crate) fn take_point_evidence(&mut self) -> Option<PointEvidence> {
        self.point_evidence.take()
    }
    pub(crate) fn excluding_process(process: u32) -> Self {
        Self {
            excluded_process: Some(process),
            ..Self::default()
        }
    }
    fn automation(&mut self) -> Result<UIAutomation, String> {
        if self.automation.is_none() {
            self.automation =
                Some(bromium_common::get_ui_automation_instance().map_err(|e| e.to_string())?);
        }
        Ok(self.automation.as_ref().unwrap().clone())
    }
    fn resolve(
        &mut self,
        a: &UIAutomation,
        request: &CaptureRequest,
        cancel: &AtomicBool,
    ) -> Result<UIElement, String> {
        let Some(target) = &request.target else {
            return a.get_root_element().map_err(|e| e.to_string());
        };
        let id = target.identity();
        if !id.is_resolvable() {
            return Err(
                "Snapshot-only occurrence cannot be re-resolved; refresh its stable parent".into(),
            );
        }
        // Handle-less references may be exposed through multiple host paths.
        // Rewalk their qualified path rather than trusting a provider-only match.
        if id.handle != 0
            && let Some(element) = self.elements.get(&id)
        {
            if id.matches_live(element) {
                return Ok(element.clone());
            }
            self.elements.remove(&id);
        }
        if target.get_handle() != 0
            && let Ok(element) = a.element_from_handle(Handle::from(target.get_handle()))
            && id.matches_live(&element)
        {
            return Ok(element);
        }
        // Native targets retain the owning-window/path fallback if direct HWND
        // resolution is unavailable (for example a popup site bridge).
        let anchor = if id.handle == 0 {
            id.native_anchor()
        } else {
            None
        };
        let path = if let Some(anchor) = anchor {
            let start = request
                .path
                .iter()
                .rposition(|p| p == anchor)
                .ok_or("Qualified occurrence has no native anchor in target path")?;
            &request.path[start..]
        } else {
            &request.path[..]
        };
        let mut element = if let Some(anchor) = anchor {
            let element = a
                .element_from_handle(Handle::from(anchor.handle))
                .map_err(|e| e.to_string())?;
            if !anchor.matches_provider(&element) {
                return Err("Native ancestor identity changed".into());
            }
            element
        } else if request.window_handle != 0 {
            a.element_from_handle(Handle::from(request.window_handle))
                .map_err(|e| e.to_string())?
        } else {
            a.get_root_element().map_err(|e| e.to_string())?
        };
        let mut context = anchor.cloned();
        for (position, expected) in path.iter().enumerate() {
            check(request.deadline, cancel)?;
            if position == 0 && expected.matches_provider(&element) {
                context = expected.child_context();
                continue;
            }
            if expected.handle == 0 && expected.ancestor.as_deref() != context.as_ref() {
                return Err("Target occurrence ancestry changed".into());
            }
            let children = children(a, &element, request.deadline, cancel)?;
            if let Some(error) = children.broken {
                return Err(error);
            }
            let mut matches = children
                .items
                .into_iter()
                .filter(|e| expected.matches_provider(e));
            element = matches
                .next()
                .ok_or("Target path changed; parent reconciliation required")?;
            if matches.next().is_some() {
                return Err("Ambiguous live identity; parent reconciliation required".into());
            }
            context = expected.child_context();
        }
        if !id.matches_provider(&element) {
            return Err("Target identity changed".into());
        }
        Ok(element)
    }
    pub(crate) fn walk(
        &mut self,
        a: &UIAutomation,
        element: UIElement,
        depth: usize,
        deadline: Instant,
        cancel: &AtomicBool,
        count: &mut usize,
        ancestor: Option<&ElementIdentity>,
    ) -> Result<Observation, String> {
        let reach = Reach::Levels(depth);
        self.visit(a, element, reach, deadline, cancel, count, ancestor)
            .map_err(String::from)
    }
    /// `WalkError::Unavailable` means `element` itself is gone; the caller, which
    /// enumerated it, decides. Unavailable descendants are handled here.
    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        a: &UIAutomation,
        element: UIElement,
        reach: Reach<'_>,
        deadline: Instant,
        cancel: &AtomicBool,
        count: &mut usize,
        ancestor: Option<&ElementIdentity>,
    ) -> Result<Observation, WalkError> {
        check(deadline, cancel)?;
        *count += 1;
        if *count > 100_000 {
            return Err("Capture node limit exceeded; coverage incomplete"
                .to_owned()
                .into());
        }
        let original_id = if log::log_enabled!(log::Level::Debug) {
            Some(element.get_runtime_id())
        } else {
            None
        };
        let cached = element
            .build_updated_cache(&cache_request(a)?)
            .map_err(|e| provider_error("BuildUpdatedCache", e))?;
        let cached_id = log::log_enabled!(log::Level::Debug).then(|| cached.get_runtime_id());
        if cached_id
            .as_ref()
            .is_some_and(|id| id.as_ref().map_or(true, |id| id.is_empty()))
        {
            log::debug!(
                "tree_missing_identity ancestry={:?} ancestor_identity={:?} name={:?} control_type={:?} native_handle={:?} class={:?} framework={:?} provider={:?} original_before={:?} cached_runtime_id={:?} original_after={:?}",
                self.diagnostic_ancestry,
                ancestor,
                cached.get_cached_name(),
                cached.get_cached_control_type(),
                cached.get_cached_native_window_handle(),
                cached.get_cached_classname(),
                cached.get_cached_framework_id(),
                cached.get_cached_provider_description(),
                original_id,
                cached_id,
                element.get_runtime_id()
            );
        }
        let mut properties = SaveUIElement::from_cache(&cached)
            .map_err(|e| provider_error("read cached properties", e))?;
        properties.qualify(ancestor);
        if let Some(evidence) = &mut self.point_evidence {
            evidence.record(|| format!(
                "original_runtime_id={original_id:?} cached_runtime_id={cached_id:?} identity={:?} name={:?} control_type={:?} bounds={:?} class={:?} framework={:?} provider={:?}",
                properties.identity(), properties.get_name(), properties.get_control_type(), properties.get_bounding_rectangle(),
                cached.get_cached_classname(), cached.get_cached_framework_id(), cached.get_cached_provider_description()));
        }
        let context = properties.child_context();
        if log::log_enabled!(log::Level::Debug) {
            self.probe.observe(&properties.identity(), &element);
        }
        // Bound retained COM references. Eviction only affects resolution cost, not identity.
        if self.elements.len() >= 100_000 {
            self.elements.clear();
        }
        if properties.get_handle() != 0 {
            self.elements.insert(properties.identity(), element.clone());
        }
        let scope = match reach {
            Reach::ChildOf(parent) => Reach::Observed(parent.child(&properties)),
            other => other,
        };
        let child_reach = match scope {
            Reach::Levels(0) | Reach::Observed(None) => None,
            Reach::Levels(levels) => Some(Reach::Levels(levels - 1)),
            Reach::Observed(Some(scope)) | Reach::ChildOf(scope) => Some(Reach::ChildOf(scope)),
        };
        let (observed_children, gap) = if let Some(child_reach) = child_reach {
            self.diagnostic_ancestry.push(format!(
                "name={:?} control_type={:?} native_handle={} runtime_id={:?}",
                properties.get_name(),
                properties.get_control_type(),
                properties.get_handle(),
                properties.get_runtime_id()
            ));
            let result = collect_children(
                || children(a, &element, deadline, cancel),
                |child| {
                    let runtime_id = child.get_runtime_id().ok()?;
                    let handle = child.get_native_window_handle().ok()?.into();
                    Some((runtime_id, handle))
                },
                |child| {
                    // Test ownership before caching properties or descending into the provider.
                    // A failed ownership lookup must not publish excluded contents as valid.
                    if let Some(process) = self.excluded_process
                        && child
                            .get_process_id()
                            .map_err(|e| provider_error("CurrentProcessId", e))?
                            == process
                    {
                        return Ok(None);
                    }
                    self.visit(
                        a,
                        child,
                        child_reach,
                        deadline,
                        cancel,
                        count,
                        context.as_ref(),
                    )
                    .map(Some)
                },
                || {
                    element
                        .build_updated_cache(&cache_request(a)?)
                        .map(|_| ())
                        .map_err(|e| provider_error("BuildUpdatedCache", e))
                },
            );
            self.diagnostic_ancestry.pop();
            let children = result?;
            for error in &children.omitted {
                log::debug!(
                    "tree_children_unavailable parent={:?} gap={:?} error={error:?}",
                    properties.identity(),
                    children.gap
                );
            }
            match children.gap {
                MembershipGap::None => {}
                MembershipGap::Skipped => self.skipped += children.omitted.len(),
                MembershipGap::Truncated => self.truncated += 1,
            }
            (Some(children.observations), children.gap)
        } else {
            (None, MembershipGap::None)
        };
        check(deadline, cancel)?;
        Ok(Observation {
            properties,
            children: observed_children,
            gap,
        })
    }
}

pub(crate) fn cache_request(a: &UIAutomation) -> Result<UICacheRequest, String> {
    let cache = a.create_cache_request().map_err(|e| e.to_string())?;
    cache
        .set_tree_scope(TreeScope::Element)
        .map_err(|e| e.to_string())?;
    for property in [
        UIProperty::Name,
        UIProperty::ClassName,
        UIProperty::ControlType,
        UIProperty::LocalizedControlType,
        UIProperty::FrameworkId,
        UIProperty::AutomationId,
        UIProperty::NativeWindowHandle,
        UIProperty::BoundingRectangle,
    ] {
        cache.add_property(property).map_err(|e| e.to_string())?;
    }
    if log::log_enabled!(log::Level::Debug) {
        cache
            .add_property(UIProperty::IsOffscreen)
            .map_err(|e| e.to_string())?;
        cache
            .add_property(UIProperty::ProviderDescription)
            .map_err(|e| e.to_string())?;
    }
    Ok(cache)
}

/// Lists control-view children. An element that vanishes midway ends the list
/// early (`broken`): its next sibling can no longer be asked for.
fn children(
    a: &UIAutomation,
    element: &UIElement,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Enumeration<UIElement>, WalkError> {
    // Control-view traversal may skip intermediate raw-view elements. Do not use
    // FindAll(Children, control-condition), which has different ancestry semantics.
    let walker = a.get_control_view_walker().map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    let mut operation = "GetFirstChildElement";
    let mut next = walker.get_first_child(element);
    loop {
        check(deadline, cancel)?;
        match next {
            Ok(child) => {
                if items.len() == 10_000 {
                    return Err("Sibling limit exceeded".to_owned().into());
                }
                operation = "GetNextSiblingElement";
                next = walker.get_next_sibling(&child);
                items.push(child);
            }
            // windows-core 0.61 Type::from_abi maps a successful null interface
            // (no child/sibling) to Error::empty(), whose HRESULT is S_OK.
            // Actual failing HRESULTs, including E_POINTER, remain errors.
            Err(e) if e.code() == 0 => {
                return Ok(Enumeration {
                    items,
                    broken: None,
                });
            }
            Err(e) => {
                return match provider_error(operation, e) {
                    WalkError::Unavailable(error) => Ok(Enumeration {
                        items,
                        broken: Some(error),
                    }),
                    failed => Err(failed),
                };
            }
        }
    }
}

pub fn resolve_live(request: &CaptureRequest) -> Result<UIElement, String> {
    let mut capture = UiaCapture::default();
    let a = capture.automation()?;
    capture.resolve(&a, request, &AtomicBool::new(false))
}

fn check(deadline: Instant, cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
        Err("Capture deadline expired".into())
    } else {
        Ok(())
    }
}

impl Capture for UiaCapture {
    fn capture(
        &mut self,
        request: &CaptureRequest,
        cancel: &AtomicBool,
    ) -> Result<Observation, String> {
        let started = Instant::now();
        let a = self.automation()?;
        let root = self.resolve(&a, request, cancel)?;
        let mut count = 0;
        self.probe = probe::Collisions::default();
        self.skipped = 0;
        self.truncated = 0;
        let result = self
            .visit(
                &a,
                root,
                match request.kind {
                    CaptureKind::Properties => Reach::Levels(0),
                    CaptureKind::Children => Reach::Levels(1),
                    CaptureKind::Observed => Reach::Observed(request.observed.as_ref()),
                    CaptureKind::Subtree => Reach::Levels(256),
                },
                request.deadline,
                cancel,
                &mut count,
                request
                    .target
                    .as_ref()
                    .and_then(|p| p.identity().ancestor)
                    .as_deref(),
            )
            .map_err(String::from);
        log::debug!(
            "tree_capture kind={:?} nodes={} elapsed_us={} success={} skipped={} truncated={}",
            request.kind,
            count,
            started.elapsed().as_micros(),
            result.is_ok(),
            self.skipped,
            self.truncated
        );
        if let Some((id, first, second)) = self.probe.take_pair() {
            log::debug!(
                "tree_collision_probe target={:?} window_handle={} shared_identity={:?} sampling=after_capture",
                request.target.as_ref().map(|p| p.get_runtime_id()),
                request.window_handle,
                id
            );
            for (label, element) in [("first", first), ("second", second)] {
                probe::inspect(&a, &element, label, request.deadline, cancel);
            }
        }
        result
    }
}

pub(crate) fn capture_legacy(
    root: Option<SaveUIElement>,
    depth: Option<usize>,
    exclude: Option<String>,
    title: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<UITree, UITreeError> {
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let mut capture = UiaCapture::default();
    let request = CaptureRequest {
        window_handle: root.as_ref().map_or(0, |p| p.get_handle()),
        path: root
            .as_ref()
            .map(|p| vec![p.identity()])
            .unwrap_or_default(),
        target: root,
        kind: CaptureKind::Children,
        observed: None,
        deadline: Instant::now() + Duration::from_secs(120),
    };
    let result = (|| {
        let a = capture.automation()?;
        let element = capture.resolve(&a, &request, &cancel)?;
        let mut observation = capture.walk(
            &a,
            element,
            depth.unwrap_or(256),
            request.deadline,
            &cancel,
            &mut 0,
            request
                .target
                .as_ref()
                .and_then(|p| p.identity().ancestor)
                .as_deref(),
        )?;
        if let Some(children) = &mut observation.children {
            children.retain(|c| {
                exclude
                    .as_ref()
                    .is_none_or(|s| c.properties.get_name() != s)
                    && title
                        .as_ref()
                        .is_none_or(|s| c.properties.get_name().contains(s))
            });
        }
        UITree::from_observation(observation)
    })();
    result.map_err(UITreeError::UIAutomation)
}
