//! Diagnostic scan of everything UI Automation exposes on the desktop.
//! Independent of every `TreeService`: nothing read here is ever published, so
//! the live trees can be compared with it. Unlike a capture, it records what
//! could not be read and carries on.
use super::{children, membership, provider_error};
use crate::{SaveUIElement, capture::cache_request};
use membership::WalkError;
use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use uiautomation::{UIAutomation, UIElement, core::UICacheRequest};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM},
        UI::{
            Accessibility::IUIAutomationElement,
            WindowsAndMessaging::{
                EnumWindows, GetClassNameW, GetWindowTextW, IsHungAppWindow, IsWindowVisible,
            },
        },
    },
    core::{AgileReference, BOOL},
};

/// Windows are read in parallel, so that a hanging application costs one worker.
const WORKERS: usize = 4;
const MAX_NODES: usize = 500_000;
const MAX_DEPTH: usize = 256;
/// The walk recurses once per level.
const STACK_BYTES: usize = 16 << 20;

#[derive(Clone, Debug)]
pub(crate) struct ScanNode {
    /// None if they could not be read, or not in time.
    pub properties: Option<SaveUIElement>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Whether `children` is complete. If not and `error` is None, time ran out.
    pub listed: bool,
    pub error: Option<String>,
}

/// Node 0 is the desktop.
#[derive(Clone, Debug)]
pub struct DesktopScan {
    nodes: Vec<ScanNode>,
    pub elapsed: Duration,
}

impl DesktopScan {
    pub(crate) fn node(&self, index: usize) -> &ScanNode {
        &self.nodes[index]
    }
    /// Every element with its depth, parents before their children.
    pub(crate) fn preorder(&self) -> impl Iterator<Item = (usize, usize)> {
        let mut stack = vec![(0, 0)];
        std::iter::from_fn(move || {
            let (index, depth) = stack.pop()?;
            let children = self.nodes[index].children.iter().rev();
            stack.extend(children.map(|&child| (child, depth + 1)));
            Some((index, depth))
        })
    }
    pub fn window_count(&self) -> usize {
        self.nodes[0].children.len()
    }
    pub fn element_count(&self) -> usize {
        self.preorder()
            .filter(|&(i, _)| self.nodes[i].properties.is_some())
            .count()
    }
    /// Elements that could not be read, or whose children could not all be listed.
    pub fn incomplete_count(&self) -> usize {
        self.preorder()
            .filter(|&(i, _)| !self.nodes[i].listed || self.nodes[i].properties.is_none())
            .count()
    }
    pub fn is_complete(&self) -> bool {
        self.incomplete_count() == 0
    }
    /// Desktop first, `node` last.
    pub(crate) fn path(&self, node: usize) -> Vec<usize> {
        let mut path = vec![node];
        while let Some(parent) = self.nodes[path[path.len() - 1]].parent {
            path.push(parent);
        }
        path.reverse();
        path
    }
    /// One line per element, indented by depth.
    pub fn write_tree(&self, out: &mut impl Write) -> io::Result<()> {
        for (index, depth) in self.preorder() {
            writeln!(out, "{:width$}{}", "", self.line(index), width = depth * 2)?;
        }
        Ok(())
    }
    pub(crate) fn line(&self, index: usize) -> String {
        let node = &self.nodes[index];
        let mut line = node
            .properties
            .as_ref()
            .map_or_else(|| "(unreadable element)".into(), describe);
        if !node.listed || node.properties.is_none() {
            let reason = node.error.as_deref().unwrap_or("time limit reached");
            let _ = write!(line, "  [INCOMPLETE: {reason:?}]");
        }
        line
    }
    #[cfg(test)]
    pub(crate) fn from_observation(observation: &crate::Observation) -> Self {
        fn add(nodes: &mut Vec<ScanNode>, o: &crate::Observation, parent: Option<usize>) -> usize {
            let index = nodes.len();
            nodes.push(ScanNode {
                properties: Some(o.properties.clone()),
                parent,
                children: vec![],
                listed: o.children.is_some(),
                error: None,
            });
            for child in o.children.iter().flatten() {
                let child = add(nodes, child, Some(index));
                nodes[index].children.push(child);
            }
            index
        }
        let mut observation = observation.clone();
        observation.qualify(None);
        let mut nodes = Vec::new();
        add(&mut nodes, &observation, None);
        Self {
            nodes,
            elapsed: Duration::ZERO,
        }
    }
}

/// Empty attributes are left out. Text is quoted and escaped, so an element
/// always takes one line.
pub(crate) fn describe(p: &SaveUIElement) -> String {
    let mut line = match p.get_control_type() {
        "" => "Unknown".to_owned(),
        control_type => control_type.to_owned(),
    };
    for (label, value) in [
        ("name", p.get_name()),
        ("automation_id", p.get_automation_id()),
        ("class", p.get_classname()),
        ("framework", p.get_framework_id()),
    ] {
        if !value.is_empty() {
            let _ = write!(line, " {label}={value:?}");
        }
    }
    if p.get_handle() != 0 {
        let _ = write!(line, " handle={}", p.get_handle());
    }
    if p.get_runtime_id().is_empty() {
        line.push_str(" runtime_id=none");
    } else {
        let id = bromium_common::format_runtime_id(p.get_runtime_id());
        let _ = write!(line, " runtime_id={id}");
    }
    let r = p.get_bounding_rectangle();
    let _ = write!(
        line,
        " rect=({}, {}, {}, {})",
        r.get_left(),
        r.get_top(),
        r.get_right(),
        r.get_bottom()
    );
    line
}

/// Shared by the scanning threads. The nodes are taken away when the caller stops
/// waiting; a thread returning late from a hanging provider then finds nothing.
struct Progress {
    nodes: Mutex<Option<Vec<ScanNode>>>,
    cancel: AtomicBool,
    deadline: Instant,
}
impl Progress {
    fn expired(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
    fn update(&self, index: usize, change: impl FnOnce(&mut ScanNode)) {
        if let Some(nodes) = self.nodes.lock().unwrap().as_mut() {
            change(&mut nodes[index]);
        }
    }
    /// None once the scan is over or too large.
    fn add(&self, parent: Option<usize>) -> Option<usize> {
        let mut nodes = self.nodes.lock().unwrap();
        let nodes = nodes.as_mut()?;
        if nodes.len() >= MAX_NODES {
            return None;
        }
        let index = nodes.len();
        nodes.push(ScanNode {
            properties: None,
            parent,
            children: vec![],
            listed: false,
            error: None,
        });
        if let Some(parent) = parent {
            nodes[parent].children.push(index);
        }
        Some(index)
    }
    /// The node stays allocated, so that other indices remain valid.
    fn unlink(&self, index: usize) {
        if let Some(nodes) = self.nodes.lock().unwrap().as_mut()
            && let Some(parent) = nodes[index].parent
        {
            nodes[parent].children.retain(|&child| child != index);
        }
    }
    fn fail(&self, index: usize, error: WalkError) {
        // Running out of time is not the element's fault; `listed` says enough.
        if !self.expired() {
            self.update(index, |n| n.error = Some(error.into()));
        }
    }
}

struct Reader<'a> {
    automation: UIAutomation,
    cache: UICacheRequest,
    progress: &'a Progress,
}
impl<'a> Reader<'a> {
    fn new(progress: &'a Progress) -> Result<Self, String> {
        let automation = bromium_common::get_ui_automation_instance().map_err(|e| e.to_string())?;
        Ok(Self {
            cache: cache_request(&automation)?,
            automation,
            progress,
        })
    }
    fn properties(
        &self,
        element: &UIElement,
        parent: Option<&SaveUIElement>,
    ) -> Result<SaveUIElement, WalkError> {
        let cached = element
            .build_updated_cache(&self.cache)
            .map_err(|e| provider_error("BuildUpdatedCache", e))?;
        let mut properties = SaveUIElement::from_cache(&cached)
            .map_err(|e| provider_error("read cached properties", e))?;
        properties.qualify(parent.and_then(SaveUIElement::child_context).as_ref());
        Ok(properties)
    }
    /// The children that could be listed, and whether that is all of them.
    fn list(&self, element: &UIElement, index: usize) -> (Vec<UIElement>, bool) {
        let read = || {
            children(
                &self.automation,
                element,
                self.progress.deadline,
                &self.progress.cancel,
            )
        };
        let mut result = read();
        // An element vanished while its siblings were being listed; try once more.
        if matches!(&result, Ok(list) if list.broken.is_some()) {
            result = read();
        }
        match result {
            Ok(list) => {
                let complete = list.broken.is_none();
                if let Some(error) = list.broken {
                    self.progress.fail(index, error.into());
                }
                (list.items, complete)
            }
            Err(error) => {
                self.progress.fail(index, error);
                (vec![], false)
            }
        }
    }
    fn read(&self, element: &UIElement, index: usize, parent: &SaveUIElement, depth: usize) {
        if self.progress.expired() {
            return;
        }
        let properties = match self.properties(element, Some(parent)) {
            Ok(properties) => properties,
            // Gone since it was listed, so not a gap in the scan either.
            Err(WalkError::Unavailable(_)) => return self.progress.unlink(index),
            Err(error) => return self.progress.fail(index, error),
        };
        self.progress
            .update(index, |n| n.properties = Some(properties.clone()));
        if depth >= MAX_DEPTH {
            return self
                .progress
                .fail(index, "depth limit reached".to_owned().into());
        }
        let (items, complete) = self.list(element, index);
        for child in items {
            if self.progress.expired() {
                return;
            }
            let Some(child_index) = self.progress.add(Some(index)) else {
                return self
                    .progress
                    .fail(index, "element limit reached".to_owned().into());
            };
            self.read(&child, child_index, &properties, depth + 1);
        }
        self.progress.update(index, |n| n.listed = complete);
    }
}

type Window = (usize, AgileReference<IUIAutomationElement>);

/// Lists the desktop, then starts the workers. Each thread holds a `done` sender.
fn start(progress: &Arc<Progress>, done: &Sender<String>) -> Result<(), String> {
    let reader = Reader::new(progress)?;
    let root = reader
        .automation
        .get_root_element()
        .map_err(|e| e.to_string())?;
    let desktop = reader.properties(&root, None).map_err(String::from)?;
    progress.add(None);
    progress.update(0, |n| n.properties = Some(desktop.clone()));
    let (items, complete) = reader.list(&root, 0);
    let mut windows = VecDeque::<Window>::new();
    for item in items {
        let Some(index) = progress.add(Some(0)) else {
            break;
        };
        let raw: &IUIAutomationElement = item.as_ref();
        match AgileReference::new(raw) {
            Ok(window) => windows.push_back((index, window)),
            Err(e) => progress.fail(index, e.to_string().into()),
        }
    }
    progress.update(0, |n| n.listed = complete);
    let windows = Arc::new(Mutex::new(windows));
    for _ in 0..WORKERS {
        let (progress, windows, desktop, done) = (
            Arc::clone(progress),
            Arc::clone(&windows),
            desktop.clone(),
            done.clone(),
        );
        spawn(move || {
            let reader = match Reader::new(&progress) {
                Ok(reader) => reader,
                Err(error) => {
                    let _ = done.send(error);
                    return;
                }
            };
            loop {
                let next = windows.lock().unwrap().pop_front();
                let Some((index, window)) = next else { break };
                match window.resolve() {
                    Ok(window) => reader.read(&UIElement::from(window), index, &desktop, 1),
                    Err(e) => progress.fail(index, e.to_string().into()),
                }
            }
        })?;
    }
    Ok(())
}
fn spawn(work: impl FnOnce() + Send + 'static) -> Result<(), String> {
    thread::Builder::new()
        .name("bromium-desktop-scan".into())
        .stack_size(STACK_BYTES)
        .spawn(work)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Reads the whole desktop, returning what was read when the deadline passes.
/// Err only if not even the desktop itself could be read.
pub fn scan_desktop(deadline: Instant) -> Result<DesktopScan, String> {
    let started = Instant::now();
    let progress = Arc::new(Progress {
        nodes: Mutex::new(Some(Vec::new())),
        cancel: AtomicBool::new(false),
        deadline,
    });
    // Disconnects when the last thread is finished.
    let (done, finished) = mpsc::channel();
    let shared = Arc::clone(&progress);
    spawn(move || {
        if let Err(error) = start(&shared, &done) {
            let _ = done.send(error);
        }
    })?;
    let mut failure = None;
    loop {
        match finished.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(error) => {
                log::warn!("desktop_scan_thread_failed error={error:?}");
                failure = Some(error);
            }
            Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => break,
        }
    }
    progress.cancel.store(true, Ordering::Relaxed);
    let mut nodes = progress.nodes.lock().unwrap().take().unwrap_or_default();
    if nodes.first().is_none_or(|n| n.properties.is_none()) {
        return Err(failure.unwrap_or_else(|| "The desktop did not respond in time".into()));
    }
    add_unresponsive(&mut nodes, unresponsive_windows());
    Ok(DesktopScan {
        nodes,
        elapsed: started.elapsed(),
    })
}

/// UI Automation waits about ten seconds for the window of a hanging application
/// and then leaves it out of the desktop's children without any error.
fn add_unresponsive(nodes: &mut Vec<ScanNode>, windows: Vec<(isize, String)>) {
    for (handle, description) in windows {
        let listed = nodes[0].children.iter().any(|&child| {
            let properties = nodes[child].properties.as_ref();
            properties.is_some_and(|p| p.get_handle() == handle)
        });
        if !listed {
            let index = nodes.len();
            nodes[0].children.push(index);
            nodes.push(ScanNode {
                properties: None,
                parent: Some(0),
                children: vec![],
                listed: false,
                error: Some(description),
            });
        }
    }
}
/// Asks Windows, not the applications, so it cannot block.
fn unresponsive_windows() -> Vec<(isize, String)> {
    unsafe extern "system" fn collect(window: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the vector below; EnumWindows calls back synchronously.
        let found = unsafe { &mut *(found.0 as *mut Vec<(isize, String)>) };
        // SAFETY: these calls accept any handle and only write to the given buffers.
        unsafe {
            if IsWindowVisible(window).as_bool() && IsHungAppWindow(window).as_bool() {
                let (mut title, mut class) = ([0; 512], [0; 256]);
                let title_length = GetWindowTextW(window, &mut title) as usize;
                let class_length = GetClassNameW(window, &mut class) as usize;
                found.push((
                    window.0 as isize,
                    format!(
                        "window '{}' (class '{}', handle {}) is not responding",
                        String::from_utf16_lossy(&title[..title_length]),
                        String::from_utf16_lossy(&class[..class_length]),
                        window.0 as isize
                    ),
                ));
            }
        }
        true.into()
    }
    let mut found = Vec::new();
    // SAFETY: the callback matches the vector passed and does not outlive this call.
    let result = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut found as isize)) };
    if let Err(error) = result {
        log::warn!("desktop_scan_window_list_failed error={error:?}");
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MembershipGap, Observation};

    #[test]
    fn an_unresponsive_window_is_listed_once_and_makes_the_scan_incomplete() {
        let window = |id, handle| Observation {
            properties: SaveUIElement::fixture(id, "App", "Window").with_handle(handle),
            children: Some(vec![]),
            gap: MembershipGap::None,
        };
        let mut desktop = window(1, 1);
        desktop.children = Some(vec![window(2, 20)]);
        let mut scan = DesktopScan::from_observation(&desktop);
        assert!(scan.is_complete());
        add_unresponsive(&mut scan.nodes, vec![(20, "known".into())]);
        assert!(scan.is_complete());
        add_unresponsive(&mut scan.nodes, vec![(30, "window 'X' hangs".into())]);
        assert_eq!((scan.incomplete_count(), scan.window_count()), (1, 2));
        assert_eq!(scan.element_count(), 2);
        let mut out = Vec::new();
        scan.write_tree(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with("  Window name=\"App\" handle=20 runtime_id=42-2"));
        assert_eq!(
            lines[2],
            "  (unreadable element)  [INCOMPLETE: \"window 'X' hangs\"]"
        );
    }
}
