//! Merges of histories made at random, compared with `git merge-tree`.
//!
//! No merge may be clean where git finds a conflict or fails, and where both are clean, the trees
//! are the same. The seed is fixed, and so is how many merges are refused: if fewer are, a check
//! may be missing, and if more are, one may refuse too much.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gitperoxide::merge::{self, Error, FastForward, Merge};
use gitperoxide::{checkout, gix, reset};
use gitperoxide_testsuite::driver::open;
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::merge::{Commit, Entries, build};

use EntryKind::{Executable, File, Submodule, Symlink};

/// Numbers that look random (SplitMix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, count: usize) -> usize {
        usize::try_from(self.next() % count as u64).expect("below a usize")
    }

    fn percent(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn of<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[self.below(values.len())]
    }
}

type Tree = BTreeMap<String, (EntryKind, String)>;

const DIRS: [&str; 7] = ["", "a/", "b/", "a/s/", "n1/", "n2/", "n2/s/"];
const NAMES: [&str; 4] = ["f", "g", "Makefile", "a"];

/// The histories of one test.
struct Histories {
    random: Random,
    /// Most files have one of a few texts, or nearly so.
    similar: bool,
}

impl Histories {
    fn path(&mut self) -> String {
        format!("{}{}", self.random.of(&DIRS), self.random.of(&NAMES))
    }

    fn text(&mut self) -> String {
        let family = if self.similar && self.random.percent(85) {
            self.random.below(2)
        } else {
            10 + self.random.below(100_000)
        };
        let text: String = (0..12)
            .map(|line| format!("text {family} {line}\n"))
            .collect();
        if self.random.percent(40) {
            self.edited(&text)
        } else {
            text
        }
    }

    fn entry(&mut self) -> (EntryKind, String) {
        match self.random.below(20) {
            0 => (Symlink, (*self.random.of(&["t1", "t2"])).to_owned()),
            1 => (Submodule, self.random.of(&["1", "2"]).repeat(40)),
            2 => (Executable, self.text()),
            3 => (File, String::new()),
            _ => (File, self.text()),
        }
    }

    fn edited(&mut self, text: &str) -> String {
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        for _ in 0..*self.random.of(&[1, 1, 2, 4]) {
            let at = self.random.below(lines.len() + 1);
            let new = format!("edit {}", self.random.below(4));
            if self.random.percent(30) || at == lines.len() {
                lines.insert(at, new);
            } else if self.random.percent(80) {
                lines[at] = new;
            } else {
                lines.remove(at);
            }
        }
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn edited_entry(&mut self, (kind, content): (EntryKind, String)) -> (EntryKind, String) {
        match kind {
            Symlink => (kind, (*self.random.of(&["t1", "t2", "t3"])).to_owned()),
            Submodule => (kind, self.random.of(&["1", "2", "3"]).repeat(40)),
            File if self.random.percent(10) => (Executable, content),
            _ => (kind, self.edited(&content)),
        }
    }

    /// `tree` after some changes.
    fn changed(&mut self, tree: &Tree) -> Tree {
        let mut tree = tree.clone();
        for _ in 0..*self.random.of(&[1, 1, 2, 3]) {
            let paths: Vec<String> = tree.keys().cloned().collect();
            if paths.is_empty() {
                break;
            }
            let path = self.random.of(&paths).clone();
            let entry = tree[&path].clone();
            match self.random.below(100) {
                0..25 => {
                    let Some((dir, _)) = path.rsplit_once('/') else {
                        continue;
                    };
                    let to = self.random.of(&["a", "b", "n1", "n2", "n3"]);
                    if dir.starts_with(to) || to.starts_with(dir) {
                        continue;
                    }
                    for path in paths {
                        if let Some(rest) = path.strip_prefix(dir)
                            && rest.starts_with('/')
                            && let Some(entry) = tree.remove(&path)
                        {
                            put(&mut tree, format!("{to}{rest}"), entry);
                        }
                    }
                }
                25..45 => {
                    tree.remove(&path);
                    let to = self.path();
                    let entry = if self.random.percent(40) {
                        self.edited_entry(entry)
                    } else {
                        entry
                    };
                    put(&mut tree, to, entry);
                }
                45..57 => {
                    tree.remove(&path);
                }
                57..80 => {
                    let edited = self.edited_entry(entry);
                    tree.insert(path, edited);
                }
                80..86 => {
                    let to = self.path();
                    put(&mut tree, to, entry);
                }
                86..95 => {
                    let (to, entry) = (self.path(), self.entry());
                    put(&mut tree, to, entry);
                }
                _ => {
                    let entry = self.entry();
                    tree.insert(path, entry);
                }
            }
        }
        tree
    }

    /// The commits of a merge: one merge base, or two.
    fn history(&mut self) -> Vec<(usize, Tree)> {
        let mut base = Tree::new();
        for _ in 0..*self.random.of(&[2, 3, 5, 8]) {
            let (path, entry) = (self.path(), self.entry());
            put(&mut base, path, entry);
        }
        let (ours, theirs) = (self.changed(&base), self.changed(&base));
        let mut commits = vec![(0, base), (1, ours), (1, theirs)];
        if self.random.percent(25) {
            let from = commits[1 + self.random.below(2)].1.clone();
            let (ours, theirs) = (self.changed(&from), self.changed(&from));
            commits.extend([(2, ours), (2, theirs)]);
        }
        commits
    }
}

impl Histories {
    /// A file of few different lines, with moved blocks, and its versions on both sides.
    fn lines(&mut self) -> Vec<(usize, Tree)> {
        const LINES: [&str; 7] = ["a\n", "b\n", "env:\n", "}\n", "\n", "  }\n", "}\r\n"];
        let base: Vec<&str> = (0..3 + self.random.below(10))
            .map(|_| *self.random.of(&LINES))
            .collect();
        let mut side = || {
            let mut lines = base.clone();
            for _ in 0..*self.random.of(&[1, 1, 2, 3]) {
                let at = self.random.below(lines.len() + 1);
                let end = (at + 1 + self.random.below(3)).min(lines.len());
                match self.random.below(4) {
                    0 => drop(lines.drain(at..end)),
                    1 => {
                        let block: Vec<&str> = lines.drain(at..end).collect();
                        let to = self.random.below(lines.len() + 1);
                        lines.splice(to..to, block);
                    }
                    2 if at < lines.len() => lines[at] = *self.random.of(&LINES),
                    _ => lines.insert(at, *self.random.of(&LINES)),
                }
            }
            lines.concat()
        };
        let (ours, theirs) = (side(), side());
        [(0, base.concat()), (1, ours), (1, theirs)]
            .map(|(parents, text)| (parents, Tree::from([("f".to_owned(), (File, text))])))
            .into()
    }
}

/// Put `entry` at `path`, in place of what is in the way.
fn put(tree: &mut Tree, path: String, entry: (EntryKind, String)) {
    tree.retain(|other, _| {
        !other.starts_with(&format!("{path}/")) && !path.starts_with(&format!("{other}/"))
    });
    tree.insert(path, entry);
}

/// Compare `count` merges, of which `refused` are refused.
fn compare(seed: u64, similar: bool, count: usize, refused: usize) {
    let mut histories = Histories {
        random: Random(seed),
        similar,
    };
    let histories = (0..count).map(|_| histories.history()).collect();
    compare_histories(histories, &[], refused);
}

/// Compare 200 merges of lines, of which `refused` are refused.
fn compare_lines(seed: u64, config: &[(&str, &str)], refused: usize) {
    let mut histories = Histories {
        random: Random(seed),
        similar: false,
    };
    let histories = (0..200).map(|_| histories.lines()).collect();
    compare_histories(histories, config, refused);
}

/// Compare one merge of each of `histories`, of which `refused` are refused.
fn compare_histories(histories: Vec<Vec<(usize, Tree)>>, config: &[(&str, &str)], refused: usize) {
    let count = histories.len();
    // All histories are in one repository, each on branches of its own.
    let names: Vec<[String; 3]> = (0..count)
        .map(|number| ["o", "t", "b"].map(|side| format!("{side}{number}")))
        .collect();
    let mut commits: Vec<Commit<'_>> = vec![("main", &[], Vec::new()), ("empty", &[], Vec::new())];
    for (history, [ours, theirs, base]) in histories.iter().zip(&names) {
        let first = commits.len();
        for (at, (parents, tree)) in history.iter().enumerate() {
            let branch = match at {
                0 => base,
                _ if at % 2 == 1 => ours,
                _ => theirs,
            };
            let parents: Vec<usize> = match (parents, at) {
                (0, _) => vec![],
                (1, _) => vec![first],
                (_, 3) => vec![first + 1, first + 2],
                _ => vec![first + 2, first + 1],
            };
            let entries: Entries<'_> = tree
                .iter()
                .map(|(path, (kind, content))| (*kind, path.as_str(), content.clone()))
                .collect();
            commits.push((branch, parents.leak(), entries));
        }
    }
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = build(&dir.path().join("repo"), Format::Sha1, &commits);
    for (key, value) in config {
        git::run(&repo.path, &["config", key, value]);
    }
    let pairs: String = names
        .iter()
        .map(|[ours, theirs, _]| format!("{ours} {theirs}\n"))
        .collect();
    let expected = by_git(&repo.path, &pairs, count);

    let own = open(&repo.path);
    let (mut counted, mut wrong) = (BTreeMap::new(), Vec::new());
    for ([ours, theirs, _], expected) in names.iter().zip(expected) {
        let result = merged_tree(&own, ours, theirs);
        let verdict = match &result {
            Ok(tree) if expected.as_ref() == Some(tree) => "clean",
            Ok(_) => {
                wrong.push(format!("{ours}: git {expected:?}, gitperoxide {result:?}"));
                "wrong"
            }
            Err(Error::Conflicts { .. }) if expected.is_none() => "conflict",
            Err(Error::Conflicts { .. }) => "conflict of gix only",
            Err(Error::Unsupported(_)) => "refused",
            // Merged, but a symbolic link or a submodule is where a directory is to be.
            Err(Error::Checkout(checkout::Error::Unsupported(_))) => "not checked out",
            Err(err) => panic!("{ours}: {err:?}"),
        };
        *counted.entry(verdict).or_insert(0) += 1;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let found = counted.get("refused").copied().unwrap_or(0);
    assert_eq!(found, refused, "{counted:?}");
    let clean = counted.get("clean").copied().unwrap_or(0);
    assert!(clean * 3 > count, "{counted:?}");
}

/// The tree of each clean merge by git.
fn by_git(repo: &Path, pairs: &str, count: usize) -> Vec<Option<String>> {
    let args = ["merge-tree", "--write-tree", "--no-messages", "--stdin"];
    let out = git::run_with(repo, &args, pairs.as_bytes(), &[]);
    // For each merge: whether it is clean, the tree, the files with conflicts, and an empty field.
    let mut fields = out.split('\0');
    (0..count)
        .map(|_| {
            let clean = fields.next().expect("whether it is clean");
            let tree = fields.next().expect("a tree").to_owned();
            while fields.next().is_some_and(|field| !field.is_empty()) {}
            (clean == "1").then_some(tree)
        })
        .collect()
}

/// The tree of merging `theirs` into `ours`, which is checked out for it.
fn merged_tree(repo: &gix::Repository, ours: &str, theirs: &str) -> Result<String, Error> {
    // Without files in between, since a checkout may refuse to replace what an earlier merge left.
    for branch in ["empty", ours] {
        let id = repo.find_reference(branch).expect("a branch").id().detach();
        reset::hard(repo, id)
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
            .expect("check out a side");
    }
    let outcome = merge::prepare(repo, theirs)
        .fast_forward(FastForward::Never)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))?;
    let commit = match outcome.merge {
        Merge::Commit { new, .. } | Merge::UpToDate { head: new } => new,
        other => panic!("{ours}: {other:?}"),
    };
    let commit = repo.find_commit(commit).expect("the commit");
    Ok(commit.tree_id().expect("its tree").to_string())
}

#[test]
fn random_merges_are_those_of_git() {
    compare(1, false, 100, 11);
}

#[test]
fn random_merges_of_similar_files_are_those_of_git_or_refused() {
    // Without the check of renames, a conflict is missed with this seed.
    compare(12, true, 100, 18);
}

#[test]
fn random_merges_of_lines_are_those_of_git() {
    compare_lines(1, &[], 0);
}

#[test]
fn random_merges_of_lines_with_diff3_are_those_of_git_or_refused() {
    compare_lines(2, &[("merge.conflictStyle", "diff3")], 0);
}

#[test]
fn random_merges_of_lines_with_union_are_those_of_git_or_refused() {
    compare_lines(3, &[("merge.default", "union")], 16);
}
