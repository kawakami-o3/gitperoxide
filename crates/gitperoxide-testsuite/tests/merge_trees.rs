//! How trees are merged: what git's merge is configured with, and where git may merge in another
//! way, which is refused. Each scenario is compared with `git merge`.

use std::collections::BTreeSet;

use gitperoxide::checkout;
use gitperoxide::merge::{Error, Merge};
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{EntryKind, Format};
use gitperoxide_testsuite::merge::{
    Commit, Entries, State, build, copy, files, git_merge, numbers, object_files, own_merge,
};

use EntryKind::{Executable, File, Submodule, Symlink};
use Expected::{Clean, Conflict, Refused};

/// What changes the repository before a merge.
type Setup<'a> = &'a dyn Fn(&Repo);

#[derive(Debug, Clone, Copy)]
enum Expected {
    /// Both merge, with the same tree.
    Clean,
    /// Both find the same paths with conflicts.
    Conflict,
    /// gitperoxide refuses, with a text that has this.
    Refused(&'static str),
}

/// Merge `side` into `main` of a repository with `commits` that `setup` changed.
#[track_caller]
fn check_history(commits: &[Commit<'_>], setup: &dyn Fn(&Repo), expected: Expected) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let theirs = build(&dir.path().join("git"), Format::Sha1, commits);
    setup(&theirs);
    let ours = copy(&theirs, &dir.path().join("own"));
    let before = (State::take(&ours), object_files(&ours));
    let result = own_merge(&ours.path, "side", |prepare| prepare);
    if !matches!(expected, Clean) {
        let after = (State::take(&ours), object_files(&ours));
        assert_eq!(after, before, "{result:?}");
    }
    match (expected, result) {
        (Clean, Ok(outcome)) => {
            assert!(matches!(outcome.merge, Merge::Commit { .. }), "{outcome:?}");
            let out = git_merge(&theirs.path, &["side"]);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                ours.git(&["ls-tree", "-r", "HEAD"]),
                theirs.git(&["ls-tree", "-r", "HEAD"])
            );
        }
        (Conflict, Err(Error::Conflicts { paths, .. })) => {
            let out = git_merge(&theirs.path, &["side"]);
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            let listed = theirs.git(&["ls-files", "-u"]);
            let expected: BTreeSet<&str> = listed
                .lines()
                .filter_map(|line| line.split('\t').nth(1))
                .collect();
            let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
            assert_eq!(paths, Vec::from_iter(expected));
        }
        (Refused(what), Err(Error::Unsupported(text))) => {
            assert!(text.contains(what), "{text}");
        }
        (expected, result) => panic!("{expected:?}: {result:?}"),
    }
}

/// Merge `theirs` into `ours`, which both come from `base`.
#[track_caller]
fn check([base, ours, theirs]: [Entries<'_>; 3], setup: &dyn Fn(&Repo), expected: Expected) {
    let commits = [
        ("base", &[][..], base),
        ("main", &[0], ours),
        ("side", &[0], theirs),
    ];
    check_history(&commits, setup, expected);
}

/// As [`check()`], also with the sides exchanged.
#[track_caller]
fn check_both([base, ours, theirs]: [Entries<'_>; 3], setup: &dyn Fn(&Repo), expected: Expected) {
    check(
        [base.clone(), ours.clone(), theirs.clone()],
        setup,
        expected,
    );
    check([base, theirs, ours], setup, expected);
}

fn nothing(_: &Repo) {}

fn config(values: &[(&'static str, &'static str)]) -> impl Fn(&Repo) + use<> {
    let values = values.to_vec();
    move |repo: &Repo| {
        for (key, value) in &values {
            repo.git(&["config", key, value]);
        }
    }
}

/// Write `text` to the file `path`, which is not committed.
fn attributes(path: &'static str, text: &'static str) -> impl Fn(&Repo) {
    move |repo: &Repo| {
        let path = repo.path.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
        std::fs::write(path, text).expect("write the attributes");
    }
}

/// `first`, and `more` after it.
fn with<'a>(mut first: Entries<'a>, more: Entries<'a>) -> Entries<'a> {
    first.extend(more);
    first
}

/// A file with the letters of `text` as lines.
fn letters(text: &str) -> String {
    text.chars().map(|letter| format!("{letter}\n")).collect()
}

/// Both sides add a line at the end, which conflicts unless the driver is `union`.
fn both_append() -> [Entries<'static>; 3] {
    ["", "ours\n", "theirs\n"].map(|end| files(&[("f", &(numbers(3, &[]) + end))]))
}

/// The sides change lines far from each other, which conflicts only if the file is binary.
fn apart() -> [Entries<'static>; 3] {
    [&[][..], &[(1, "ours")], &[(9, "theirs")]].map(|edit| files(&[("f", &numbers(9, edit))]))
}

// What conflicts.

#[test]
fn conflicts_of_each_kind_are_found() {
    let text = numbers(20, &[]);
    let edited = numbers(20, &[(3, "edited")]);
    check(both_append(), &nothing, Conflict);
    check(apart(), &nothing, Clean);
    // Added by both.
    check(
        [
            files(&[("k", "k\n")]),
            files(&[("k", "k\n"), ("new", "1\n")]),
            files(&[("k", "k\n"), ("new", "2\n")]),
        ],
        &nothing,
        Conflict,
    );
    // Changed by one and removed by the other.
    check_both(
        [
            files(&[("k", "k\n"), ("f", &text)]),
            files(&[("k", "k\n"), ("f", &edited)]),
            files(&[("k", "k\n")]),
        ],
        &nothing,
        Conflict,
    );
    // A file and a directory.
    check_both(
        [
            files(&[("k", "k\n")]),
            files(&[("k", "k\n"), ("d", "file\n")]),
            files(&[("k", "k\n"), ("d/f", "below\n")]),
        ],
        &nothing,
        Conflict,
    );
    // Renamed to different paths.
    check(
        [
            files(&[("f", &text)]),
            files(&[("g", &text)]),
            files(&[("h", &edited)]),
        ],
        &nothing,
        Conflict,
    );
    // Renamed to where the other added a file.
    check_both(
        [
            files(&[("k", "k\n"), ("f", &text)]),
            files(&[("k", "k\n"), ("g", &text)]),
            files(&[("k", "k\n"), ("f", &edited), ("g", "other\n")]),
        ],
        &nothing,
        Conflict,
    );
}

// Settings.

#[test]
fn the_diff_algorithm_is_that_of_git() {
    // Found by trying short texts: it conflicts unless the algorithm of Myers is used.
    let scene = || ["daee}d", "daeze}d", "da}eed"].map(|text| files(&[("f", &letters(text))]));
    check(scene(), &nothing, Conflict);
    for (algorithm, expected) in [
        ("histogram", Conflict),
        ("myers", Clean),
        ("Default", Clean),
    ] {
        check(scene(), &config(&[("diff.algorithm", algorithm)]), expected);
    }
}

#[test]
fn renames_are_followed_as_configured() {
    let scene = || {
        [
            files(&[("k", "k\n"), ("f", &numbers(20, &[]))]),
            files(&[("k", "k\n"), ("g", &numbers(20, &[(3, "ours")]))]),
            files(&[("k", "k\n"), ("f", &numbers(20, &[(17, "theirs")]))]),
        ]
    };
    check_both(scene(), &nothing, Clean);
    for (values, expected) in [
        (&[("merge.renames", "false")][..], Conflict),
        (&[("diff.renames", "false")], Conflict),
        (
            &[("diff.renames", "false"), ("merge.renames", "true")],
            Clean,
        ),
        (&[("merge.renames", "copies")], Clean),
        (&[("merge.renameLimit", "0")], Clean),
        (&[("merge.renameLimit", "1")], Clean),
    ] {
        check_both(scene(), &config(values), expected);
    }
    // A copy does not get the changes of the other side.
    let copied = [
        files(&[("f", &numbers(20, &[]))]),
        files(&[
            ("f", &numbers(20, &[(3, "ours")])),
            ("copy", &numbers(20, &[])),
        ]),
        files(&[("f", &numbers(20, &[(17, "theirs")]))]),
    ];
    check_both(copied, &config(&[("merge.renames", "copies")]), Clean);
}

/// gix looks at no renames if there are more files than the limit, which git counts otherwise.
#[test]
fn more_renames_than_the_limit_are_refused() {
    let many = |dir: &'static str, edit: &'static str| -> Entries<'static> {
        ["1", "2", "3"]
            .iter()
            .map(|name| {
                let path: &'static str = format!("{dir}/{name}").leak();
                let text: String = (0..20)
                    .map(|line| {
                        if line == 5 && !edit.is_empty() {
                            format!("{edit}\n")
                        } else {
                            format!("file {name} {line}\n")
                        }
                    })
                    .collect();
                (File, path, text)
            })
            .collect()
    };
    let scene = || [many("a", ""), many("b", "ours"), many("a", "")];
    let changed = || {
        let [base, ours, _] = scene();
        let mut theirs = many("a", "");
        theirs[0].2 += "theirs\n";
        [base, ours, theirs]
    };
    let limit = |limit| config(&[("merge.renameLimit", limit)]);
    check_both(changed(), &limit("2"), Refused("renamed files"));
    check_both(changed(), &limit("3"), Clean);
    // Without a change on the other side, renames do not matter.
    check_both(
        [
            with(many("a", ""), files(&[("k", "1\n")])),
            with(many("b", "ours"), files(&[("k", "1\n")])),
            with(many("a", ""), files(&[("k", "2\n")])),
        ],
        &limit("2"),
        Clean,
    );
}

#[test]
fn directory_renames_are_followed_as_configured() {
    let (one, two) = (numbers(20, &[]), letters("abcdefghijkl"));
    let scene = || {
        [
            files(&[("old/1", &one), ("old/2", &two)]),
            files(&[("new/1", &one), ("new/2", &two)]),
            files(&[("old/1", &one), ("old/2", &two), ("old/n", "n\n")]),
        ]
    };
    let set = |value| config(&[("merge.directoryRenames", value)]);
    check_both(scene(), &nothing, Conflict);
    check_both(scene(), &set("conflict"), Conflict);
    check_both(scene(), &set("bogus"), Conflict);
    check_both(scene(), &set("false"), Clean);
    check_both(scene(), &set("true"), Refused("merge.directoryRenames"));
    let off = config(&[
        ("merge.directoryRenames", "true"),
        ("merge.renames", "false"),
    ]);
    check_both(scene(), &off, Clean);
}

// Attributes.

/// git reads `merge` from the files of the worktree alone.
#[test]
fn the_merge_driver_is_chosen_by_the_worktree() {
    let union = "f merge=union\n";
    check(both_append(), &attributes(".gitattributes", union), Clean);
    let committed = |at: &[usize]| {
        let mut scene = both_append();
        for at in at {
            scene[*at].push((File, ".gitattributes", union.to_owned()));
        }
        scene
    };
    check(committed(&[0, 1, 2]), &nothing, Clean);
    check(committed(&[2]), &nothing, Conflict);
    let removed = |repo: &Repo| {
        std::fs::remove_file(repo.path.join(".gitattributes")).expect("remove the attributes");
    };
    check(committed(&[0, 1, 2]), &removed, Conflict);
    check(
        apart(),
        &attributes(".gitattributes", "f -merge\n"),
        Conflict,
    );
    check(
        apart(),
        &attributes(".gitattributes", "f merge=binary\n"),
        Conflict,
    );
    check(
        apart(),
        &attributes(".gitattributes", "f merge=none\n"),
        Clean,
    );
    check(both_append(), &config(&[("merge.default", "union")]), Clean);
    check(apart(), &config(&[("merge.default", "binary")]), Conflict);
    let set = |repo: &Repo| {
        config(&[("merge.default", "union")])(repo);
        attributes(".gitattributes", "f merge\n")(repo);
    };
    check(both_append(), &set, Conflict);
}

#[test]
fn configured_merge_drivers_are_refused_where_they_are_needed() {
    let refused = Refused("a merge driver");
    let driver = |name: &'static str, key: &'static str, value: &'static str| {
        move |repo: &Repo| {
            repo.git(&["config", &format!("merge.{name}.{key}"), value]);
            let text = format!("f merge={name}\n");
            std::fs::write(repo.path.join(".gitattributes"), text).expect("write");
        }
    };
    check(apart(), &driver("mine", "driver", "true"), refused);
    check(apart(), &driver("mine", "name", "x"), refused);
    check(apart(), &driver("mine", "other", "x"), refused);
    check(apart(), &driver("union", "name", "x"), refused);
    let default = config(&[("merge.default", "mine"), ("merge.mine.driver", "true")]);
    check(apart(), &default, refused);
    // Only one side changed the file.
    let [base, ours, _] = apart();
    let one_sided = [base.clone(), ours, with(base, files(&[("new", "n\n")]))];
    check(one_sided, &driver("mine", "driver", "true"), Clean);
}

/// git takes the attributes of the path of the result, and gix those of our path.
#[test]
fn renamed_files_with_other_attributes_are_refused() {
    let scene = || {
        [
            files(&[("f", &numbers(9, &[]))]),
            files(&[("f", &(numbers(9, &[]) + "ours\n"))]),
            files(&[("g", &(numbers(9, &[]) + "theirs\n"))]),
        ]
    };
    let refused = Refused("merge attribute differs");
    for text in ["f merge=union\n", "g merge=union\n", "g -merge\n"] {
        check_both(scene(), &attributes(".gitattributes", text), refused);
    }
    let all = attributes(".gitattributes", "* merge=union\n");
    check_both(scene(), &all, Clean);
}

/// Files without line ends in common are similar as text, for which git ignores CR before LF.
#[test]
fn files_are_binary_for_renames_as_their_diff_attribute_says() {
    let crlf = |end: &str| numbers(40, &[]).replace('\n', "\r\n") + end;
    let scene = |attributes: Option<&str>| {
        let entries = |path: &'static str, text: String| {
            let mut entries = files(&[(path, &text)]);
            if let Some(text) = attributes {
                entries.push((File, ".gitattributes", text.to_owned()));
            }
            entries
        };
        [
            entries("f", numbers(40, &[])),
            entries("g", crlf("")),
            entries("h", crlf("z\n")),
        ]
    };
    let removed = |repo: &Repo| {
        std::fs::remove_file(repo.path.join(".gitattributes")).expect("remove the attributes");
    };
    let binary = config(&[("diff.x.binary", "true")]);
    check_both(scene(None), &nothing, Conflict);
    check_both(
        scene(None),
        &attributes(".gitattributes", "* -diff\n"),
        Clean,
    );
    check_both(scene(Some("* -diff\n")), &nothing, Clean);
    // git takes those of the index then.
    check_both(scene(Some("* -diff\n")), &removed, Clean);
    check_both(scene(Some("* diff=x\n")), &binary, Clean);
    check_both(scene(Some("* diff=x\n")), &nothing, Conflict);
}

/// The attributes of where a file was, in a directory that both sides moved away, tell whether its
/// renames are found.
#[test]
fn attribute_files_of_directories_that_are_gone_are_checked() {
    let scene = || {
        [
            files(&[("d/f", &numbers(40, &[]))]),
            files(&[("e/f", &numbers(40, &[(3, "ours")]))]),
            files(&[("e/f", &numbers(40, &[(30, "theirs")]))]),
        ]
    };
    check_both(scene(), &nothing, Clean);

    let dir = tempfile::tempdir().expect("create temporary directory");
    let [base, ours, theirs] = scene();
    let commits = [
        ("base", &[][..], base),
        ("main", &[0], ours),
        ("side", &[0], theirs),
    ];
    let repo = build(&dir.path().join("repo"), Format::Sha1, &commits);
    let long: &str = format!("f x{}\n", " a".repeat(1100)).leak();
    attributes("d/.gitattributes", long)(&repo);
    let result = own_merge(&repo.path, "side", |prepare| prepare);
    assert!(
        matches!(
            result,
            Err(Error::Checkout(checkout::Error::Unsupported(_)))
        ),
        "{result:?}"
    );
}

/// Identical files are paired first, so that others that are similar to them do not matter.
#[test]
fn renames_of_similar_files_without_changes_are_followed() {
    let (one, two) = (numbers(40, &[]), numbers(40, &[(20, "two")]));
    let edited = numbers(40, &[(3, "theirs")]);
    let scene = [
        files(&[("a", &one), ("b", &two)]),
        files(&[("c", &one), ("d", &two)]),
        files(&[("a", &edited), ("b", &two)]),
    ];
    check_both(scene, &nothing, Clean);
}

/// A change of theirs stays in the file they changed, and is not made in our copy of it.
#[test]
fn copies_are_not_followed() {
    let text = numbers(40, &[]);
    let ours = numbers(40, &[(3, "ours")]);
    let theirs = numbers(40, &[(30, "theirs")]);
    let scene = || {
        [
            files(&[("f", &text)]),
            files(&[("f", &ours), ("g", &text)]),
            files(&[("f", &theirs)]),
        ]
    };
    check_both(scene(), &nothing, Clean);
    check_both(scene(), &config(&[("merge.renames", "copies")]), Clean);
}

#[test]
fn attribute_files_that_are_read_differently_are_refused() {
    let long: &str = format!("f merge=union{}\n", " a".repeat(1100)).leak();
    let linked = |repo: &Repo| {
        std::fs::write(repo.git_dir.join("other"), "f merge=union\n").expect("write");
        #[cfg(unix)]
        std::os::unix::fs::symlink(".git/other", repo.path.join(".gitattributes")).expect("link");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(".git/other", repo.path.join(".gitattributes"))
            .expect("link");
    };
    let setups: [&dyn Fn(&Repo); 2] = [&attributes(".gitattributes", long), &linked];
    for setup in setups {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let [base, ours, theirs] = both_append();
        let commits = [
            ("base", &[][..], base),
            ("main", &[0], ours),
            ("side", &[0], theirs),
        ];
        let repo = build(&dir.path().join("repo"), Format::Sha1, &commits);
        setup(&repo);
        let before = (State::take(&repo), object_files(&repo));
        let result = own_merge(&repo.path, "side", |prepare| prepare);
        assert!(
            matches!(
                result,
                Err(Error::Checkout(checkout::Error::Unsupported(_)))
            ),
            "{result:?}"
        );
        assert_eq!((State::take(&repo), object_files(&repo)), before);
    }
}

// Which file became which.

/// The same text in two directories that both moved. gix puts the change into the wrong file.
#[test]
fn renames_of_similar_files_are_refused() {
    let refused = Refused("similar to each other");
    let (text, edited) = (numbers(30, &[]), numbers(30, &[(5, "theirs")]));
    let moved = |a: &'static str, b: &'static str| files(&[(a, &text), (b, &text)]);
    check_both(
        [
            moved("a/conf", "b/conf"),
            moved("x/conf", "y/conf"),
            files(&[("a/conf", &text), ("b/conf", &edited)]),
        ],
        &nothing,
        refused,
    );
    // One source that two destinations are similar to, and two sources for one destination.
    let other = numbers(30, &[(9, "other")]);
    check_both(
        [
            files(&[("k", "k\n"), ("f", &text)]),
            files(&[
                ("k", "k\n"),
                ("g", &other),
                ("h", &numbers(30, &[(20, "h")])),
            ]),
            files(&[("k", "k\n"), ("f", &edited)]),
        ],
        &nothing,
        refused,
    );
    check_both(
        [
            files(&[("f", &text), ("e", &other)]),
            files(&[("g", &numbers(30, &[(20, "g")]))]),
            files(&[("f", &edited), ("e", &other)]),
        ],
        &nothing,
        refused,
    );
    // Where the other side did not change them, it does not matter.
    check_both(
        [
            with(moved("a/conf", "b/conf"), files(&[("k", "1\n")])),
            with(moved("x/conf", "y/conf"), files(&[("k", "1\n")])),
            with(moved("a/conf", "b/conf"), files(&[("k", "2\n")])),
        ],
        &nothing,
        Clean,
    );
    // It is certain for a file that was moved as it is.
    check_both(
        [
            files(&[("a/conf", &text), ("b/conf", &other)]),
            files(&[("x/conf", &text), ("b/conf", &other)]),
            files(&[("a/conf", &edited), ("b/conf", &other)]),
        ],
        &nothing,
        Clean,
    );
}

/// A file added to a directory that moved makes the files that were in it matter.
#[test]
fn renames_that_tell_where_a_directory_moved_are_checked() {
    let text = numbers(30, &[]);
    check_both(
        [
            files(&[("o/f", &text), ("b/f", &text), ("r", "r\n")]),
            files(&[("n/f", &text), ("r", "r\n")]),
            files(&[
                ("o/f", &text),
                ("b/f", &text),
                ("r", "r\n"),
                ("o/s/new", "q\n"),
            ]),
        ],
        &nothing,
        Refused("similar to each other"),
    );
}

/// git takes the file of one side as it is, which loses a change or not by who renamed it.
#[test]
fn a_rename_to_where_both_have_the_same_file_is_refused() {
    let text = numbers(6, &[]);
    check_both(
        [
            files(&[("c", &text)]),
            files(&[("a", &text)]),
            files(&[("a", &text), ("c", &numbers(6, &[(3, "theirs")]))]),
        ],
        &attributes(".gitattributes", "* merge=union\n"),
        Refused("the same file"),
    );
}

/// gix drops the file of one side.
#[test]
fn a_change_of_kind_next_to_a_path_that_both_added_is_refused() {
    let text = numbers(20, &[]);
    let refused = Refused("replaced by something else");
    for (kind, content) in [(Symlink, "target".to_owned()), (Submodule, "1".repeat(40))] {
        check_both(
            [
                files(&[("k", "k\n"), ("conf", &text)]),
                with(
                    files(&[("k", "k\n")]),
                    vec![
                        (kind, "conf", content),
                        (Symlink, "new", "other".to_owned()),
                    ],
                ),
                files(&[("k", "k\n"), ("new", &text)]),
            ],
            &nothing,
            refused,
        );
    }
}

// Submodules.

#[test]
fn submodules_are_merged_unless_both_sides_moved_them() {
    let at = |digit: &str| {
        with(
            files(&[("k", "k\n")]),
            vec![(Submodule, "sub", digit.repeat(40))],
        )
    };
    let without = || files(&[("k", "k\n")]);
    let edited = with(files(&[("k", "2\n")]), at("1").split_off(1));
    check_both([at("1"), at("2"), edited], &nothing, Clean);
    check([at("1"), at("2"), at("2")], &nothing, Clean);
    check_both([at("1"), at("2"), without()], &nothing, Conflict);
    check_both(
        [at("1"), at("2"), at("3")],
        &nothing,
        Refused("a submodule"),
    );
}

// Several merge bases.

/// `main` and `side` both merge `a` and `b`, which come from `base`, and then change `k`.
fn criss_cross<'a>([base, a, b, merged]: [Entries<'a>; 4]) -> [Commit<'a>; 5] {
    let with_k = |text: &str| with(merged.clone(), files(&[("k", text)]));
    [
        ("base", &[], with(base, files(&[("k", &numbers(9, &[]))]))),
        ("a", &[0], with(a, files(&[("k", &numbers(9, &[]))]))),
        ("b", &[0], with(b, files(&[("k", &numbers(9, &[]))]))),
        ("main", &[1, 2], with_k(&numbers(9, &[(1, "ours")]))),
        ("side", &[2, 1], with_k(&numbers(9, &[(9, "theirs")]))),
    ]
}

#[test]
fn several_merge_bases_are_merged_first() {
    let text = |edit: &[(usize, &str)]| files(&[("f", &numbers(30, edit))]);
    let clean = || {
        criss_cross([
            text(&[]),
            text(&[(1, "a")]),
            text(&[(30, "b")]),
            text(&[(1, "a"), (30, "b")]),
        ])
    };
    check_history(&clean(), &nothing, Clean);
    check_history(
        &clean(),
        &config(&[("merge.directoryRenames", "true")]),
        Refused("merge.directoryRenames"),
    );
    check_history(
        &criss_cross([
            text(&[]),
            text(&[(1, "a")]),
            text(&[(1, "b")]),
            text(&[(1, "resolved")]),
        ]),
        &nothing,
        Refused("conflict with each other"),
    );
    // The rules for the merge count for that of the merge bases too.
    let same = numbers(30, &[]);
    let edited = numbers(30, &[(5, "b")]);
    check_history(
        &criss_cross([
            files(&[("a/conf", &same), ("b/conf", &same)]),
            files(&[("x/conf", &same), ("y/conf", &same)]),
            files(&[("a/conf", &same), ("b/conf", &edited)]),
            files(&[("x/conf", &same), ("y/conf", &edited)]),
        ]),
        &nothing,
        Refused("similar to each other"),
    );
}

#[test]
fn merge_bases_without_a_common_history_are_refused() {
    let commits: [Commit<'_>; 4] = [
        ("a", &[], files(&[("a", "a\n")])),
        ("b", &[], files(&[("b", "b\n")])),
        (
            "main",
            &[0, 1],
            files(&[("a", "a\n"), ("b", "b\n"), ("m", "m\n")]),
        ),
        (
            "side",
            &[1, 0],
            files(&[("a", "a\n"), ("b", "b\n"), ("s", "s\n")]),
        ),
    ];
    check_history(&commits, &nothing, Refused("no history in common"));
}

/// A value of the attribute `diff` without a driver of that name leaves it to the content whether a
/// file is binary, where CR before LF counts.
#[test]
fn renamed_binary_files_are_found_whether_their_diff_driver_is_configured() {
    let text = |end: &str| format!("\0\n{}", numbers(50, &[]).replace('\n', end));
    let (lf, crlf) = (text("\n"), text("\r\n"));
    let scene = || {
        [
            files(&[("f.bin", &lf)]),
            files(&[("g.bin", &crlf)]),
            vec![(Executable, "f.bin", lf.clone())],
        ]
    };
    let named = attributes(".gitattributes", "*.bin diff=exif\n");
    check_both(scene(), &nothing, Conflict);
    check_both(scene(), &named, Conflict);
    let configured = |repo: &Repo| {
        named(repo);
        config(&[("diff.exif.textconv", "exif")])(repo);
    };
    check_both(scene(), &configured, Conflict);
}

/// Of three files that one side removed, the first and the last are similar to the one it added.
#[test]
fn another_similar_source_is_found_wherever_it_is() {
    let other: String = (0..40).map(|line| format!("other {line}\n")).collect();
    let (first, last) = (numbers(40, &[]), numbers(40, &[(10, "last")]));
    let scene = [
        files(&[("a", &first), ("b", &other), ("c", &last)]),
        files(&[("x", &numbers(40, &[(20, "ours")]))]),
        files(&[
            ("a", &numbers(40, &[(30, "theirs")])),
            ("b", &other),
            ("c", &last),
        ]),
    ];
    check_both(scene, &nothing, Refused("similar to each other"));
}

/// The commit of a submodule is not read as a tree.
#[test]
fn files_in_place_of_a_submodule_are_merged() {
    let submodule = || (Submodule, "s", "1".repeat(40));
    let scene = [
        with(files(&[("a", &numbers(40, &[]))]), vec![submodule()]),
        with(
            files(&[("b", &numbers(40, &[(3, "ours")]))]),
            vec![submodule()],
        ),
        files(&[("a", &numbers(40, &[(30, "theirs")])), ("s/d/f", "f\n")]),
    ];
    check(scene, &nothing, Clean);
}

/// `info/attributes` takes precedence over the files of the worktree.
#[test]
fn info_attributes_apply() {
    let setup = |info: &'static str| {
        move |repo: &Repo| {
            attributes(".gitattributes", "f merge=binary\n")(repo);
            std::fs::create_dir_all(repo.git_dir.join("info")).expect("create a directory");
            std::fs::write(repo.git_dir.join("info/attributes"), info).expect("write");
        }
    };
    check(both_append(), &setup("other merge=union\n"), Conflict);
    check(both_append(), &setup("f merge=union\n"), Clean);
}

/// Attribute files that are read differently may decide what conflicts, so they are refused before
/// conflicts are reported: the global one, those of directories that one side has, and the one in
/// the index where the worktree has none.
#[test]
fn attribute_files_are_checked_before_conflicts() {
    let long: &str = format!("* x{}\n", " a".repeat(1100)).leak();
    let global = |repo: &Repo| {
        let path = repo.git_dir.join("attributes");
        std::fs::write(&path, long).expect("write the attributes");
        let path = path.to_str().expect("a path in UTF-8");
        repo.git(&["config", "core.attributesFile", path]);
    };
    let of_ours = attributes("o/.gitattributes", long);
    let of_theirs = attributes("t/.gitattributes", long);
    let of_index = |repo: &Repo| {
        std::fs::remove_file(repo.path.join(".gitattributes")).expect("remove the attributes");
    };
    let setups: [(&str, Setup<'_>); 5] = [
        ("none", &nothing),
        ("global", &global),
        ("ours", &of_ours),
        ("theirs", &of_theirs),
        ("index", &of_index),
    ];
    for (name, setup) in setups {
        let scene = [("base", "r"), ("ours", "o/x"), ("theirs", "t/x")].map(|(text, path)| {
            let mut entries = files(&[("f", text), (path, "x\n")]);
            if name == "index" {
                entries.push((File, ".gitattributes", long.to_owned()));
            }
            entries
        });
        let [base, ours, theirs] = scene;
        let commits = [
            ("base", &[][..], base),
            ("main", &[0], ours),
            ("side", &[0], theirs),
        ];
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = build(&dir.path().join("repo"), Format::Sha1, &commits);
        setup(&repo);
        let result = own_merge(&repo.path, "side", |prepare| prepare);
        let is_expected = match &result {
            Err(Error::Conflicts { .. }) => name == "none",
            Err(Error::Checkout(checkout::Error::Unsupported(_))) => name != "none",
            _ => false,
        };
        assert!(is_expected, "{name}: {result:?}");
    }
}

/// The attribute of a path counts for all that is merged at a path it was renamed to.
#[test]
fn attributes_count_for_all_files_that_arrive_at_a_path() {
    let other: String = (0..40).map(|line| format!("other {line}\n")).collect();
    let scene = [
        files(&[("b", &numbers(40, &[])), ("r", "r\n")]),
        files(&[("d/a", &other), ("r", "r\n")]),
        files(&[("d/a", &numbers(40, &[(3, "theirs")])), ("r", "r\n")]),
    ];
    check(
        scene,
        &attributes(".gitattributes", "b -merge\n"),
        Refused("merge attribute differs"),
    );
}

/// Words, each on a line of its own.
fn words(texts: [&str; 3]) -> [Entries<'static>; 3] {
    texts.map(|text| {
        let lines: String = text.split(' ').map(|word| format!("{word}\n")).collect();
        files(&[("f", &lines)])
    })
}

#[test]
fn lines_are_merged_as_git_merges_them() {
    for texts in [
        ["A B C D", "C D A B D", "A B D"],
        ["b b a", "b b b a", "b a b a b"],
        ["env env step4 env", "env env env", "env step0 env env"],
    ] {
        check(words(texts), &nothing, Conflict);
    }
    check(words(["b }", "c b b } }", "b } }"]), &nothing, Clean);
}

#[test]
fn lines_are_merged_as_git_merges_them_with_diff3() {
    let setup = |algorithm| {
        config(&[
            ("merge.conflictStyle", "diff3"),
            ("diff.algorithm", algorithm),
        ])
    };
    for (algorithm, texts) in [
        ("myers", ["{ = =", "x1 { { =", "{ ="]),
        ("histogram", ["} b a b b a", "b a a b b", "} b a a b b"]),
    ] {
        check(
            words(texts),
            &setup(algorithm),
            Refused("git may merge in another way"),
        );
    }
    // The same change on both sides is merged.
    check(
        words(["a b c d e", "a x c d e", "a x c d y"]),
        &setup("histogram"),
        Clean,
    );
}

#[test]
fn union_merges_lines_as_git_does() {
    let union = attributes(".gitattributes", "f merge=union\n");
    check(
        words([
            "top x y end",
            "top o1 } = } = ) o2 end",
            "top t1 } = } = ) t2 end",
        ]),
        &union,
        Refused("git may merge in another way"),
    );
    // One place where nothing is in common is merged.
    check(words(["a b c", "a x c", "a y c"]), &union, Clean);
    // With the other styles, no place is.
    let setup = |repo: &Repo| {
        union(repo);
        config(&[("merge.conflictStyle", "zdiff3")])(repo);
    };
    check(
        words(["a b c", "a x c", "a y c"]),
        &setup,
        Refused("git may merge in another way"),
    );
}

/// A submodule in the merge base is not read as a file.
#[test]
fn files_in_place_of_a_submodule_are_merged_without_a_base() {
    let other: String = (0..40).map(|line| format!("other {line}\n")).collect();
    let text = numbers(40, &[]);
    let scene = [
        with(
            files(&[("d1/b", &text)]),
            vec![(Submodule, "d3/b", "1".repeat(40))],
        ),
        files(&[("d1/b", &text), ("d3/b", &other)]),
        files(&[("d3/b", &text)]),
    ];
    let union = attributes(".gitattributes", "b merge=union\n");
    check(scene, &union, Clean);
}

/// Where a changed file is renamed to a path that both sides have, its lines are merged first, and
/// the result with the other file.
#[test]
fn files_that_are_merged_twice_are_refused_unless_they_are_plain_text() {
    let lines = |words: &str| -> String {
        let common = (0..20).map(|line| format!("l{line}"));
        let words = words.split(' ').map(str::to_owned).chain(common);
        words.map(|word| format!("{word}\n")).collect()
    };
    let scene = |[base, ours, theirs]: [&str; 3], other: Option<&str>| {
        let (ours, theirs) = (lines(ours), lines(theirs));
        let other = other.map_or_else(|| ours.clone(), str::to_owned);
        [
            files(&[("a", &lines(base))]),
            files(&[("c", &ours)]),
            files(&[("a", &theirs), ("c", &other)]),
        ]
    };
    let twice = Refused("renamed to where both sides added one");
    let union_twice = [
        "top x y end",
        "top o1 } = } = ) o2 end",
        "top t1 } = } = ) t2 end",
    ];
    let union = attributes(".gitattributes", "* merge=union\n");
    check(scene(union_twice, Some("zz1\nzz2\n")), &union, twice);

    let edited = ["p x q r s y z", "p X q r s Y z", "p X q r s y z"];
    let configured = |repo: &Repo| {
        attributes(".gitattributes", "a merge=mine\n")(repo);
        config(&[("merge.mine.driver", "cp %B %A")])(repo);
    };
    check(scene(edited, None), &configured, twice);

    let same_result = ["} b a b b a", "b a a b b", "} b a a b b"];
    let diff3 = config(&[("merge.conflictStyle", "diff3")]);
    check(scene(same_result, None), &diff3, twice);

    check(scene(edited, Some("zz1\nzz2\n")), &nothing, Conflict);
}

#[test]
fn binary_files_conflict_with_union_and_diff3_too() {
    let scene = ["a\0\nb\n", "a\0\nc\n", "a\0\nd\n"].map(|text| files(&[("f", text)]));
    let setup = |repo: &Repo| {
        attributes(".gitattributes", "f merge=union\n")(repo);
        config(&[("merge.conflictStyle", "diff3")])(repo);
    };
    check(scene, &setup, Conflict);
}

#[test]
fn symbolic_links_conflict_with_diff3_too() {
    let link = |target: &str| vec![(Symlink, "f", target.to_owned())];
    let diff3 = config(&[("merge.conflictStyle", "diff3")]);
    check(["a", "b", "c"].map(link), &diff3, Conflict);
    // Both replace a file.
    check(
        [files(&[("f", "a\n")]), link("b"), link("c")],
        &diff3,
        Conflict,
    );
}
