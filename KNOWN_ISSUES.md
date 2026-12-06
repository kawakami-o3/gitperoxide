# Known issues

This register lists the known gix issues that affect gitperoxide.

- **Worked around**: gitperoxide takes a different path from gix. The entry is paired with a
  test-suite scenario that reproduces the issue; when a driver written against the gix API alone
  passes that scenario, the entry is considered resolved.
- **Accepted**: gitperoxide behaves as gix does. The result differs from git but is valid on disk.

| Issue | Affects | How gitperoxide handles it | Category | Scenario |
|---|---|---|---|---|
| A gix 0.91 ref transaction does not check a new ref name against packed refs for a directory conflict (`a` and `a/b`). Conflicts with loose refs and reflogs are detected. | Creating remote-tracking refs after a push. When the conflicting ref is packed without a reflog, as `git clone` leaves remote-tracking refs, both `a` and `a/b` would exist, which git never creates. | Before creating a remote-tracking ref, gitperoxide checks loose and packed refs for a conflict in both directions and reports the failure on the ref's result instead of writing. | Worked around | `tracking_ref_name_conflicts_do_not_fail_the_push` |
| A gix 0.91 ref transaction offers no way to set the previous value of a reflog-only edit (`RefLog::Only` without `deref`); it is recorded as zero. A `deref` edit records it correctly but follows at most four symbolic refs. | Reflog lines of symbolic remote-tracking refs (such as `origin/HEAD`) when the pushed ref is up to date, when the chain of symbolic refs is longer than four, or when the pushed ref is deleted. | The lines are written with a zero previous value, where git records the resolved previous value. Ref values, new values and messages match git. | Accepted | `up_to_date_through_a_symbolic_tracking_ref_writes_reflog_lines`, `chains_of_symbolic_tracking_refs`, `deletions_through_symbolic_tracking_refs` |
