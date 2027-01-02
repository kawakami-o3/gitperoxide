//! Whether git may merge the lines of a file in another way than gix.
//!
//! Both find the same changed lines, and differ in what they do where changes of both sides
//! overlap: with the styles `diff3` and `zdiff3`, gix takes changes with the same result for one,
//! and git for a conflict. With the driver `union`, they split and join such places differently.

use std::ops::Range;

use gix::diff::blob::{Algorithm, Diff, InternedInput, sources::byte_lines};
use gix::merge::plumbing::blob::builtin_driver::text::ConflictStyle;

/// Changed lines: where they were, and where they are.
type Hunk = (Range<u32>, Range<u32>);

/// The changes of one side, and its lines.
type Side<'a, 'b> = (&'b [Hunk], &'b [&'a [u8]]);

/// How the lines are merged.
#[derive(Clone, Copy)]
pub(super) struct How {
    pub(super) algorithm: Algorithm,
    pub(super) style: ConflictStyle,
    pub(super) is_union: bool,
}

impl How {
    /// Whether git merges all files like gix.
    pub(super) fn is_safe(self) -> bool {
        self.style == ConflictStyle::Merge && !self.is_union
    }

    /// Whether git may merge `ours` and `theirs`, which come from `base`, in another way.
    pub(super) fn may_differ(self, [base, ours, theirs]: [&[u8]; 3]) -> bool {
        if self.is_safe() {
            return false;
        }
        let [base, ours, theirs] = [base, ours, theirs].map(|data| byte_lines(data).collect());
        let (by_ours, by_theirs) = (self.hunks(&base, &ours), self.hunks(&base, &theirs));
        let overlaps: Vec<[Vec<&[u8]>; 2]> = overlaps(&by_ours, &by_theirs)
            .into_iter()
            .map(|(our, their)| [(our, &ours[..]), (their, &theirs[..])])
            .filter(|[our, their]| !is_same(*our, *their))
            .map(|[our, their]| results(&base, our, their))
            .collect();
        if !self.is_union {
            return overlaps.iter().any(|[our, their]| our == their);
        }
        match &overlaps[..] {
            [] => false,
            // Nothing to split or to join.
            [[our, their]] => {
                self.style != ConflictStyle::Merge || self.hunks(our, their).len() != 1
            }
            _ => true,
        }
    }

    fn hunks(self, old: &Vec<&[u8]>, new: &Vec<&[u8]>) -> Vec<Hunk> {
        let mut input = InternedInput::default();
        input.update_before(old.iter().copied());
        input.update_after(new.iter().copied());
        let mut diff = Diff::compute(self.algorithm, &input);
        diff.postprocess_no_heuristic(&input);
        diff.hunks().map(|hunk| (hunk.before, hunk.after)).collect()
    }
}

/// Whether both sides made one and the same change.
fn is_same(ours: Side<'_, '_>, theirs: Side<'_, '_>) -> bool {
    match (ours.0, theirs.0) {
        ([our], [their]) => our.0 == their.0 && part(ours.1, &our.1) == part(theirs.1, &their.1),
        _ => false,
    }
}

/// The changes of both sides that overlap or touch each other, in groups.
fn overlaps<'a>(ours: &'a [Hunk], theirs: &'a [Hunk]) -> Vec<(&'a [Hunk], &'a [Hunk])> {
    let starts_by =
        |hunks: &[Hunk], at: usize, end| hunks.get(at).is_some_and(|h| h.0.start <= end);
    let mut groups = Vec::new();
    let (mut our, mut their) = (0, 0);
    while our < ours.len() && their < theirs.len() {
        let first = (our, their);
        let mut end = ours[our].0.start.min(theirs[their].0.start);
        loop {
            if starts_by(ours, our, end) {
                end = end.max(ours[our].0.end);
                our += 1;
            } else if starts_by(theirs, their, end) {
                end = end.max(theirs[their].0.end);
                their += 1;
            } else {
                break;
            }
        }
        if our > first.0 && their > first.1 {
            groups.push((&ours[first.0..our], &theirs[first.1..their]));
        }
    }
    groups
}

/// The lines that each side has in place of those of `base` from the first change to the last.
fn results<'a>(base: &[&'a [u8]], ours: Side<'a, '_>, theirs: Side<'a, '_>) -> [Vec<&'a [u8]>; 2] {
    let ranges = || ours.0.iter().chain(theirs.0).map(|hunk| &hunk.0);
    let start = ranges().map(|range| range.start).min().unwrap_or(0);
    let end = ranges().map(|range| range.end).max().unwrap_or(0);
    [ours, theirs].map(|(hunks, lines)| {
        let (mut out, mut at) = (Vec::new(), start);
        for (before, after) in hunks {
            out.extend(part(base, &(at..before.start)));
            out.extend(part(lines, after));
            at = before.end;
        }
        out.extend(part(base, &(at..end)));
        out
    })
}

fn part<'a, 'b>(lines: &'b [&'a [u8]], range: &Range<u32>) -> &'b [&'a [u8]] {
    &lines[range.start as usize..range.end as usize]
}
