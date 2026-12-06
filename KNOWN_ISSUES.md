# Known issues

This register lists the places where gitperoxide takes a different path from gix because of a known
gix issue. Each entry is paired with a test-suite scenario that reproduces the issue. When a driver
written against the gix API alone passes that scenario, the entry is considered resolved.

| Issue | Affects | How gitperoxide handles it | Scenario |
|---|---|---|---|
| A gix 0.91 ref transaction does not check a new ref name against packed refs for a directory conflict (`a` and `a/b`). Conflicts with loose refs and reflogs are detected. | Creating remote-tracking refs after a push. When the conflicting ref is packed without a reflog, as `git clone` leaves remote-tracking refs, both `a` and `a/b` would exist, which git never creates. | Before creating a remote-tracking ref, gitperoxide checks loose and packed refs for a conflict in both directions and reports the failure on the ref's result instead of writing. | `tracking_ref_name_conflicts_do_not_fail_the_push` |
