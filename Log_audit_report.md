# Bromium log analysis and root cause assessment

**Overall finding: Bromium is experiencing two distinct reliability problems.** The first is a UI Automation ancestry mismatch that causes coordinate lookups to fail. The second, more persistent problem is repeated capture failures against an Outlook window, creating substantial background processing and delaying other UI-tree operations.

The supplied Rust source code explains how both failures propagate through the Python library. The evidence points to a combination of inconsistent Windows UI Automation provider behaviour and weaknesses in Bromium's recovery and scheduling logic. 

## 1. Log summary

| Metric | Finding |
|---|---:|
| Log period | 23 December 2026, 11:27:13 to 12:07:25 | Log entries | 
| 14,303 | Explicit ERROR records | 3 | WARN records | 9 | Failed tree 
| repairs | 346 | Tree capture operations | 1,419 | Successful tree 
| commits | 1,098 | Coordinate lookup failures | 3 | Maximum capture 
| queue wait | 1,342.9 seconds | Median capture queue wait | 3.93 
| seconds |

The important distinction is that the three ERROR records do not represent the entire problem. Most tree-repair failures are recorded at DEBUG level.

### Capture performance

| Capture type | Operations | Failed | Median duration | Maximum 
| duration |
|---|---:|---:|---:|---:|
| Subtree | 833 | 320 | 2,207 ms | 13,695 ms | Children | 497 | 5 | 309 
| ms | 22,070 ms | Properties | 89 | 0 | 45 ms | 564 ms |

A successful tree commit takes approximately **78 ms at the median**, with a maximum of 1,285 ms.

These measurements indicate that both Windows UI Automation acquisition and Bromium's tree-publication processing contribute to latency.

## 2. Root cause: Coordinate lookup fails because UIA ancestry is inconsistent

**Severity: High | Confidence: High for the failure mechanism**

Three coordinate queries fail during the initial part of the session.

The relevant records occur at:

- 11:27:58.029
- 11:28:17.250
- 11:28:31.236

The affected application exposes a Windows Forms window containing authentication-related UI.

The first two failures involve:

```text
target_type="Document"
target_name="Sign in to your account"
```

The third involves:

```text
target_type="Group"
target_name="Please wait Organization banner logo"
```

All three fail with:

```text
Point ancestry occurrence is missing or ambiguous
matches=0
```

The subsequent recovery attempt reports:

```text
scoped fallback failed:
hit element was not found in the scoped capture ```

### What happens in the source code

The failure originates in the coordinate lookup implementation:

**`crates/uitree/src/point_probe.rs`**

The algorithm:

1. Calls `UIAutomation::element_from_point()` to identify the element beneath the cursor.
2. Uses the control-view tree walker to obtain its ancestors.
3. Captures each ancestor's immediate children.
4. Attempts to match the previously discovered child against the newly captured children.
5. Rejects the result if the occurrence cannot be matched uniquely.

The critical logic is in `join_spine_verified()`:

```rust
let matches: Vec<_> = children
    .iter()
    .enumerate()
    .filter(|(_, c)| c.properties.identity() == identity)
    .map(|(i, _)| i)
    .collect();

if matches.len() != 1 {
    // Reject the ancestry
}
```

In the observed failures, `matches.len()` is zero.

**This establishes that the child identified through upward traversal was not found among the children returned by downward enumeration.**

### Why the fallback also fails

The Python API invokes:

```rust
resolve_point_with_fallback(...)
```

in `crates/bromium/src/windriver.rs`.

After a structural ancestry failure, `crates/uitree/src/point_fallback.rs` attempts a complete capture of the relevant window.

It then tries to relocate the original target using:

- Provider identity.
- Control type.
- Class name.
- Element name.
- Automation ID.
- Bounding rectangle.

The fallback cannot find a matching element.

This is important because it suggests the problem is not simply an outdated cached tree.

**Most likely underlying cause:** The Windows Forms authentication UI exposes different or unstable accessibility relationships during hit-testing and control-view enumeration.

The changing authentication screen may contribute, but the log does not establish whether the provider is temporarily changing its hierarchy or consistently omitting these controls.

### Recommended correction

I would not remove Bromium's identity validation. That could cause automation to interact with the wrong control.

Instead:

1. Capture the raw-view and control-view ancestry for the failing element.
2. Compare `IUIAutomation::CompareElements()` results with runtime-ID equality.
3. Determine whether the element is omitted from downward control-view enumeration but remains reachable through raw-view traversal.
4. Introduce a narrowly scoped recovery path for verified provider inconsistencies.
5. Preserve the existing fail-closed behaviour when identity cannot be established.

The existing `point_ancestry_mismatch` diagnostic implementation already provides much of the evidence needed.

A regression test should reproduce the same Windows Forms hierarchy and confirm that a missing child cannot silently be replaced by another element.

---

## 3. Root cause: Repeated Outlook capture failures

**Severity: High | Confidence: High for the repeated failure; medium for the underlying COM failure**

This is the most persistent problem in the log.

Of the 346 failed tree repairs:

- **343** report `An event was unable to invoke any of the subscribers`.
- **3** report `Target path changed; parent reconciliation required`.

The dominant affected region is:

```text
target=8
kind=Subtree
runtime_id=[42, 67380]
window_handle=67380
name="Inbox - ___.___@___.___ - Outlook"
```

Target 8 accounts for 319 failed repairs.

Failures continue through 12:07:21, shortly before the log ends.

### Source-code explanation

The capture worker is implemented in:

**`crates/uitree/src/service.rs`**

The service uses a single worker to process pending captures.

A failed capture enters the following recovery branch:

```rust
Err(error) => {
    if let Some(d) = s.dirty.get_mut(&id) {
        d.error = Some(format!("{phase}: {error}"));
        d.retry_at =
            Instant::now() + Duration::from_secs(1);
    }
}
```

The important issue is the fixed retry interval.

When a capture repeatedly fails:

1. The region remains dirty.
2. The error is retained.
3. The worker schedules another attempt after one second.
4. The same Windows UI Automation operation may fail again.
5. The cycle continues.

The code has no exponential backoff or failure-based circuit breaker.

### What causes the COM error?

The message:

```text
An event was unable to invoke any of the subscribers ```

is propagated from the underlying UI Automation operation.

The capture implementation in `crates/uitree/src/capture.rs` performs repeated provider calls, including:

```rust
element.build_updated_cache(...)
walker.get_first_child(...)
walker.get_next_sibling(...)
```

The log establishes that the capture operation fails, but it does not identify which individual COM call first returns this error.

Therefore, I would distinguish two causes:

**Underlying failure:** A UI Automation operation against the Outlook accessibility hierarchy returns a COM error.

**Bromium design weakness:** The library repeatedly retries the failing region without sufficiently limiting the work consumed by that region.

The second cause is directly established by the supplied source.

### Recommended correction

Implement per-region exponential backoff.

For example:

```text
Failure 1: retry after 1 second
Failure 2: retry after 2 seconds
Failure 3: retry after 4 seconds
Failure 4: retry after 8 seconds
...
Maximum delay: 60 seconds
```

Reset the failure counter after successful capture.

I would also introduce:

- A circuit breaker after five consecutive failures.
- A diagnostic distinction between provider-call failures and tree-publication failures.
- A shorter background capture budget.
- Recovery triggered by relevant new events or explicit user requests.

A circuit breaker must still permit requested recovery. Otherwise, an application that becomes healthy again could remain permanently inaccessible.

---

## 4. Root cause: Excessive capture work and queue latency

**Severity: High for performance | Confidence: High**

The log shows that background processing is expensive even when capture operations succeed.

The largest observed capture queue wait exceeds 22 minutes.

This does not mean a single COM call necessarily blocked for 22 minutes. The logged queue wait measures how long a scheduled region remained pending, potentially including retries and time spent processing other regions.

### Source-code explanation

Three implementation decisions compound the problem.

**A. Broad event invalidation**

In `crates/uitree/src/service.rs`, the WinEvent handler frequently falls through to:

```rust
_ => mark(&mut s, window, CaptureKind::Subtree), ```

Consequently, ordinary UI activity can schedule an entire window-subtree capture.

**B. Expensive provider traversal**

In `crates/uitree/src/capture.rs`, each visited element requires a cache update and additional UI Automation traversal calls.

This is particularly expensive for large Outlook and Chromium accessibility trees.

**C. Full-tree publication**

In `crates/uitree/src/uiexplore_xml.rs`, `commit()` performs:

```rust
let mut candidate = self.clone();

candidate.merge(target, observation)?;
candidate.rebuild()?;

*self = candidate;
```

Even a one-element property update causes a complete tree clone and rebuild.

The capture worker calls this while holding the shared service-state mutex.

This explains why a relatively small update can introduce disproportionate processing overhead.

### Recommended correction

Prioritize these improvements:

1. Reduce unnecessary subtree invalidations.
2. Avoid repeatedly capturing persistently failing regions.
3. Replace full-tree snapshot cloning with immutable shared snapshots using `Arc`.
4. Move expensive candidate construction outside the service-state lock.
5. Cache or incrementally rebuild XML projections.
6. Reuse UI Automation cache requests and investigate cached tree-walker navigation.

The largest performance improvement is likely to come from reducing the number of full-window captures before optimizing individual COM calls.

---

## 5. Additional findings

### XPath warnings are not necessarily errors

The nine WARN records concern reusable XPath candidates whose uniqueness has not been verified across complete coverage.

The source deliberately emits this warning when a coordinate lookup returns a candidate rather than a fully verified locator.

These warnings should not be treated as failed lookups.

However, scripts should not assume these locators uniquely identify a control without validation.

### Debug and Trace logging increase processing costs

The session uses Trace logging.

The supplied source enables additional diagnostic provider calls at Debug level, including identity, ancestry, and hit-testing probes.

Furthermore, `crates/bromium/src/logging.rs` flushes the log writer after every record.

This creates additional I/O and synchronization overhead.

For normal operation, use Info logging and enable Debug or Trace only for targeted reproduction.

### No evidence of a complete tree-service shutdown

Despite repeated capture failures, the service continues publishing successful revisions.

The log reaches revision 1096.

This indicates that the service remains operational during the recorded period, although particular regions remain unreliable.


