//! Merges compared with `git merge --no-edit`, each run in a copy of the same repository.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::merge::{self, Error, FastForward, Merge, Prepare};
use gitperoxide::{checkout, gix, reset};
use gitperoxide_testsuite::driver::open;
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::merge::{
    State, build, commit_without_times, copy, files, git_merge, numbers, object_files, own_merge,
};

type Configure = fn(Prepare<'_>) -> Prepare<'_>;
type Make = fn(&Path, Format) -> Repo;

/// `main` and `side`, which both changed the file `f` and added one.
fn diverged(path: &Path, format: Format) -> Repo {
    build(
        path,
        format,
        &[
            (
                "base",
                &[],
                files(&[("f", &numbers(9, &[])), ("same", "s\n")]),
            ),
            (
                "main",
                &[0],
                files(&[
                    ("f", &numbers(9, &[(1, "ours")])),
                    ("same", "s\n"),
                    ("m", "m\n"),
                ]),
            ),
            (
                "side",
                &[0],
                files(&[
                    ("f", &numbers(9, &[(9, "theirs")])),
                    ("same", "s\n"),
                    ("dir/s", "s\n"),
                ]),
            ),
        ],
    )
}

/// As [`diverged()`], with `main` at the merge base.
fn behind(path: &Path, format: Format) -> Repo {
    let repo = diverged(path, format);
    repo.git(&["reset", "--quiet", "--hard", "base"]);
    repo.git(&["update-ref", "-d", "ORIG_HEAD"]);
    repo
}

/// Merge `name` in copies of the repository that `make` and `setup` make, with `args` for git and
/// `configure` for gitperoxide, and check that both succeed and leave the same. Returns what was
/// merged.
#[track_caller]
fn compare(
    make: Make,
    setup: &dyn Fn(&Repo),
    name: &str,
    args: &[&str],
    configure: Configure,
) -> Merge {
    let mut merged = None;
    for format in Format::ALL {
        let what = format!("{} {args:?} {name}", format.as_str());
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = make(&dir.path().join("git"), format);
        setup(&theirs);
        let ours = copy(&theirs, &dir.path().join("own"));
        let mut all = args.to_vec();
        all.push(name);
        let out = git_merge(&theirs.path, &all);
        assert!(out.status.success(), "{what}: {out:?}");
        let old = git::rev_parse(&ours.path, "HEAD");
        let outcome =
            own_merge(&ours.path, name, configure).unwrap_or_else(|err| panic!("{what}: {err:?}"));
        let (theirs_id, ours_id) = (theirs.id("HEAD"), ours.id("HEAD"));
        assert_eq!(
            State::take(&ours).without_id(&ours_id),
            State::take(&theirs).without_id(&theirs_id),
            "{what}"
        );
        assert!(ours.leftovers().is_empty(), "{what}");
        let (expected_old, expected_new) = match &outcome.merge {
            Merge::UpToDate { head } => (Some(head.to_string()), head.to_string()),
            Merge::FastForward { old, new } => (Some(old.to_string()), new.to_string()),
            Merge::Initial { new } => (None, new.to_string()),
            Merge::Commit { old, new, .. } => {
                assert_eq!(
                    commit_without_times(&ours),
                    commit_without_times(&theirs),
                    "{what}"
                );
                (Some(old.to_string()), new.to_string())
            }
            other => panic!("{what}: {other:?}"),
        };
        assert_eq!((expected_old, expected_new), (old, ours_id), "{what}");
        assert_eq!(
            outcome.checkout.is_none(),
            matches!(outcome.merge, Merge::UpToDate { .. }),
            "{what}"
        );
        merged = Some(outcome.merge);
    }
    merged.expect("a merge for each format")
}

#[track_caller]
fn compare_commit(setup: &dyn Fn(&Repo), name: &str, args: &[&str], configure: Configure) {
    let merged = compare(diverged, setup, name, args, configure);
    assert!(matches!(merged, Merge::Commit { .. }), "{merged:?}");
}

/// Merge with gitperoxide alone, which must fail and leave everything as it is, objects included.
#[track_caller]
fn fails(make: Make, setup: &dyn Fn(&Repo), name: &str, configure: Configure) -> Error {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = make(&dir.path().join("repo"), Format::Sha1);
    setup(&repo);
    let before = (State::take(&repo), object_files(&repo));
    let err = own_merge(&repo.path, name, configure).expect_err("the merge fails");
    assert_eq!((State::take(&repo), object_files(&repo)), before, "{err:?}");
    assert!(repo.leftovers().is_empty(), "{err:?}");
    err
}

/// As [`fails()`], where the merge is refused with a text that has `what`.
#[track_caller]
fn refused(make: Make, setup: &dyn Fn(&Repo), configure: Configure, what: &str) {
    match fails(make, setup, "side", configure) {
        Error::Unsupported(text) => assert!(text.contains(what), "{text}"),
        other => panic!("{what}: {other:?}"),
    }
}

fn nothing(_: &Repo) {}

fn default(prepare: Prepare<'_>) -> Prepare<'_> {
    prepare
}

fn write(repo: &Repo, path: &str, content: &str) {
    let path = repo.path.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
    std::fs::write(path, content).expect("write the file");
}

fn read(repo: &Repo, path: &str) -> String {
    std::fs::read_to_string(repo.path.join(path)).expect("read the file")
}

fn config(key: &'static str, value: &'static str) -> impl Fn(&Repo) {
    move |repo: &Repo| {
        repo.git(&["config", "--add", key, value]);
    }
}

// What is merged, and the message.

/// Refs of each kind to `side`, and to an annotated tag of it.
fn refs(repo: &Repo) {
    let message = "tag subject\n\n# tag body  \n\n\nlast";
    repo.git(&[
        "tag",
        "--cleanup=verbatim",
        "-a",
        "-m",
        message,
        "v1",
        "side",
    ]);
    repo.git(&["tag", "light", "side"]);
    for (name, target) in [
        ("refs/remotes/o/x", "side"),
        ("refs/remotes/o/t", "refs/tags/v1"),
        ("refs/other/c", "side"),
        ("refs/other/t", "refs/tags/v1"),
        ("refs/heads/tagged", "side"),
        ("refs/heads/config", "side"),
        ("refs/heads/index", "side"),
    ] {
        repo.git(&["update-ref", name, target]);
    }
    for (name, target) in [
        ("refs/remotes/o/HEAD", "refs/remotes/o/x"),
        ("refs/heads/sym", "refs/tags/v1"),
        ("refs/heads/alias", "refs/remotes/o/x"),
    ] {
        repo.git(&["symbolic-ref", name, target]);
    }
}

#[test]
fn the_message_names_what_is_merged() {
    for name in [
        "side",
        "heads/side",
        "refs/heads/side",
        "v1",
        "tags/v1",
        "refs/tags/v1",
        "light",
        "o/x",
        "o",
        "o/t",
        "remotes/o/HEAD",
        "sym",
        "alias",
        "other/c",
        "refs/other/t",
        "config",
        "index",
    ] {
        compare_commit(&refs, name, &[], default);
    }
}

#[test]
fn a_commit_is_merged_by_its_id() {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = diverged(&dir.path().join("git"), format);
        let ours = copy(&theirs, &dir.path().join("own"));
        let id = theirs.id("side");
        // A branch of that name does not count. git merges the commit too, but has no message then.
        ours.git(&["update-ref", &format!("refs/heads/{id}"), "base"]);
        let out = git_merge(&theirs.path, &[&id]);
        assert!(out.status.success(), "{out:?}");
        own_merge(&ours.path, &id.to_uppercase(), default).expect("upper case is an id too");
        ours.git(&["reset", "--quiet", "--hard", "HEAD^"]);
        own_merge(&ours.path, &id, default).expect("merge");
        assert_eq!(commit_without_times(&ours), commit_without_times(&theirs));
    }
}

#[test]
fn messages_are_cleaned_up_as_configured() {
    for cleanup in ["default", "whitespace", "scissors", "verbatim", "bogus"] {
        let setup = |repo: &Repo| {
            refs(repo);
            repo.git(&["config", "commit.cleanup", cleanup]);
        };
        if cleanup == "bogus" {
            refused(diverged, &setup, default, "commit.cleanup");
            continue;
        }
        compare_commit(&setup, "side", &[], default);
        compare_commit(&setup, "v1", &[], default);
        let message = "\n\nsubject  \n\n\n# body\t\n\n";
        compare_commit(&setup, "v1", &["-m", message], |p| {
            p.message("\n\nsubject  \n\n\n# body\t\n\n")
        });
    }
    refused(
        diverged,
        &config("commit.cleanup", "strip"),
        default,
        "commit.cleanup=strip",
    );
}

#[test]
fn the_branch_is_named_unless_it_is_suppressed() {
    let on = |branch: &'static str, patterns: &'static [&'static str]| {
        move |repo: &Repo| {
            if branch == "HEAD" {
                repo.git(&["checkout", "--quiet", "--detach"]);
            } else {
                repo.git(&["checkout", "--quiet", "-b", branch]);
            }
            for pattern in patterns {
                repo.git(&["config", "--add", "merge.suppressDest", pattern]);
            }
        }
    };
    for (branch, patterns) in [
        ("topic", &[][..]),
        ("master", &[]),
        ("HEAD", &[]),
        ("HEAD", &["HEAD"]),
        ("master", &["topic"]),
        ("master", &[""]),
        ("a/b", &["a/*"]),
        ("a/b/c", &["a/*"]),
        ("a/b/c", &["a/**"]),
        ("topic", &["topic", ""]),
        ("topic", &["", "to?ic"]),
    ] {
        compare_commit(&on(branch, patterns), "side", &[], default);
    }
}

#[test]
fn names_that_are_no_refs_are_not_found() {
    let setup = |repo: &Repo| {
        refs(repo);
        for name in ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "@x"] {
            repo.git(&["update-ref", &format!("refs/heads/{name}"), "side"]);
        }
        repo.git(&["update-ref", "ORIG_HEAD", "side"]);
        repo.git(&["update-ref", "refs/main/x", "side"]);
        for name in [
            "worktrees/x/HEAD",
            "main-worktree/HEAD",
            "worktrees/x/refs/a",
        ] {
            repo.git(&["update-ref", &format!("refs/heads/{name}"), "side"]);
        }
        let linked = repo.git_dir.join("worktrees/x");
        std::fs::create_dir_all(&linked).expect("create directories");
        std::fs::write(linked.join("HEAD"), repo.id("main")).expect("write");
    };
    for name in [
        "HEAD",
        "@",
        "-",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "side~0",
        "side^{commit}",
        "@{-1}",
        ":/c2",
        "missing",
        "refs/heads/missing",
        "",
        "..",
        "../config",
        "worktrees/x/HEAD",
        "worktrees/x/refs/a",
        "main-worktree/HEAD",
        "1111111111111111111111111111111111111111",
    ] {
        match fails(diverged, &setup, name, default) {
            Error::NotFound(found) => assert_eq!(found, name),
            other => panic!("{name}: {other:?}"),
        }
    }
    let dir = tempfile::tempdir().expect("create temporary directory");
    let short = diverged(&dir.path().join("repo"), Format::Sha1).id("side")[..10].to_owned();
    let err = fails(diverged, &setup, &short, default);
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[test]
fn branches_named_like_the_refs_of_worktrees_are_merged() {
    for name in ["worktrees/x", "worktrees/x/y", "main-worktree/x"] {
        let setup = |repo: &Repo| {
            repo.git(&["update-ref", &format!("refs/heads/{name}"), "side"]);
        };
        compare_commit(&setup, name, &[], default);
    }
}

#[test]
fn what_leads_to_no_commit_is_refused() {
    let setup = |repo: &Repo| {
        let blob = git::blob(&repo.path, b"a blob");
        repo.git(&["update-ref", "refs/tags/blob", &blob]);
        repo.git(&["tag", "-a", "-m", "t", "tagged-blob", &blob]);
    };
    for name in ["blob", "tagged-blob"] {
        let err = fails(diverged, &setup, name, default);
        assert!(matches!(err, Error::NotACommit(_)), "{name}: {err:?}");
    }
}

#[test]
fn signed_tags_and_ids_of_tags_are_refused() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = diverged(&dir.path().join("repo"), Format::Sha1);
    repo.git(&["tag", "-a", "-m", "t", "v1", "side"]);
    let id = repo.id("refs/tags/v1");
    let err = own_merge(&repo.path, &id, default).expect_err("refused");
    assert!(
        matches!(&err, Error::Unsupported(what) if what.contains("id of a tag")),
        "{err:?}"
    );
    let body = "t\n-----BEGIN SSH SIGNATURE-----\nx\n-----END SSH SIGNATURE-----\n";
    repo.git(&["tag", "-a", "-m", body, "signed", "side"]);
    let err = own_merge(&repo.path, "signed", default).expect_err("refused");
    assert!(
        matches!(&err, Error::Unsupported(what) if what.contains("signed tag")),
        "{err:?}"
    );
}

// Fast-forwards, and nothing to merge.

#[test]
fn head_is_moved_forward_if_it_can_be() {
    for name in ["side", "v1", "light", "o"] {
        let merged = compare(behind, &refs, name, &[], default);
        assert!(matches!(merged, Merge::FastForward { .. }), "{merged:?}");
    }
    let only: Configure = |p| p.fast_forward(FastForward::Only);
    let merged = compare(behind, &nothing, "side", &["--ff-only"], only);
    assert!(matches!(merged, Merge::FastForward { .. }), "{merged:?}");
    let never: Configure = |p| p.fast_forward(FastForward::Never);
    let merged = compare(behind, &nothing, "side", &["--no-ff"], never);
    assert!(matches!(merged, Merge::Commit { .. }), "{merged:?}");
    let message: Configure = |p| p.message("m");
    compare(behind, &nothing, "side", &["-m", "m"], message);
    let detached = |repo: &Repo| {
        repo.git(&["checkout", "--quiet", "--detach"]);
    };
    compare(behind, &detached, "side", &[], default);
}

/// git makes a merge commit for a tag that the repository does not have under its own name.
#[test]
fn a_tag_under_another_name_is_kept_by_a_merge_commit() {
    let setup = |repo: &Repo| {
        refs(repo);
        repo.git(&["update-ref", "refs/tags/v2", "refs/tags/v1"]);
        repo.git(&["tag", "-d", "v1"]);
    };
    for name in ["v2", "o/t", "refs/other/t"] {
        let merged = compare(behind, &setup, name, &[], default);
        assert!(matches!(merged, Merge::Commit { .. }), "{merged:?}");
        let only: Configure = |p| p.fast_forward(FastForward::Only);
        let merged = compare(behind, &setup, name, &["--ff-only"], only);
        assert!(matches!(merged, Merge::FastForward { .. }), "{merged:?}");
    }
}

#[test]
fn merge_ff_is_followed() {
    for (values, is_forward) in [
        (&["true"][..], true),
        (&["false"], false),
        (&["only"], true),
        (&[""], false),
        (&["ONLY"], true),
        (&["false", "bogus"], false),
        (&["only", "no"], false),
    ] {
        let setup = |repo: &Repo| {
            for value in values {
                repo.git(&["config", "--add", "merge.ff", value]);
            }
        };
        let merged = compare(behind, &setup, "side", &[], default);
        assert_eq!(
            matches!(merged, Merge::FastForward { .. }),
            is_forward,
            "{values:?}"
        );
        let allow: Configure = |p| p.fast_forward(FastForward::Allow);
        let merged = compare(behind, &setup, "side", &["--ff"], allow);
        assert!(matches!(merged, Merge::FastForward { .. }), "{merged:?}");
    }
    let err = fails(diverged, &config("merge.ff", "only"), "side", default);
    assert!(matches!(err, Error::NotFastForward { .. }), "{err:?}");
}

/// What a merge or other commands left in the git directory.
fn old_state(repo: &Repo) {
    for name in [
        "MERGE_RR",
        "MERGE_MSG",
        "MERGE_MODE",
        "MERGE_LABELS",
        "SQUASH_MSG",
    ] {
        std::fs::write(repo.git_dir.join(name), "").expect("write the file");
    }
    repo.git(&["update-ref", "AUTO_MERGE", "main^{tree}"]);
}

#[test]
fn state_of_earlier_merges_is_removed() {
    compare(behind, &old_state, "side", &[], default);
    compare_commit(&old_state, "side", &[], default);
    for make in [diverged, behind] {
        for name in ["main", "base"] {
            let merged = compare(make, &old_state, name, &[], default);
            assert!(matches!(merged, Merge::UpToDate { .. }), "{merged:?}");
        }
    }
    let never: Configure = |p| p.fast_forward(FastForward::Never);
    compare(diverged, &old_state, "base", &["--no-ff"], never);
}

#[test]
fn an_unborn_branch_is_created() {
    let unborn = |repo: &Repo| {
        refs(repo);
        repo.git(&["rm", "-r", "--quiet", "."]);
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/fresh"]);
    };
    for name in ["side", "v1"] {
        let merged = compare(diverged, &unborn, name, &[], default);
        assert!(matches!(merged, Merge::Initial { .. }), "{merged:?}");
    }
    refused(
        diverged,
        &unborn,
        |p| p.fast_forward(FastForward::Never),
        "unborn",
    );
}

#[test]
fn unrelated_histories_are_merged_if_allowed() {
    let make = |path: &Path, format| {
        build(
            path,
            format,
            &[
                ("main", &[], files(&[("a", "a\n"), ("both", "b\n")])),
                ("side", &[], files(&[("b", "b\n"), ("both", "b\n")])),
            ],
        )
    };
    let err = fails(make, &nothing, "side", default);
    assert!(matches!(err, Error::UnrelatedHistories), "{err:?}");
    let allow: Configure = |p| p.allow_unrelated_histories(true);
    compare(
        make,
        &nothing,
        "side",
        &["--allow-unrelated-histories"],
        allow,
    );
}

/// Where history ends, git merges from there, also if the objects beyond are present.
#[test]
fn the_boundary_of_a_shallow_repository_ends_history() {
    let shallow = |repo: &Repo| {
        let ids = format!("{}\n{}\n", repo.id("main"), repo.id("side"));
        std::fs::write(repo.git_dir.join("shallow"), ids).expect("write the boundary");
    };
    let err = fails(diverged, &shallow, "side", default);
    assert!(matches!(err, Error::UnrelatedHistories), "{err:?}");
    let graph = |repo: &Repo| {
        repo.git(&["commit-graph", "write", "--reachable"]);
    };
    compare_commit(&graph, "side", &[], default);
    let both = |repo: &Repo| {
        graph(repo);
        shallow(repo);
    };
    let err = fails(diverged, &both, "side", default);
    assert!(matches!(err, Error::UnrelatedHistories), "{err:?}");
}

// The worktree and the index.

#[test]
fn local_changes_are_kept() {
    let setup = |repo: &Repo| {
        write(repo, "same", "changed\n");
        write(repo, "untracked", "u\n");
        std::fs::remove_file(repo.path.join("m")).expect("remove the file");
    };
    compare_commit(&setup, "side", &[], default);
    // git writes files that are missing.
    let missing = |repo: &Repo| {
        std::fs::remove_file(repo.path.join("f")).expect("remove the file");
    };
    compare_commit(&missing, "side", &[], default);
    compare(behind, &missing, "side", &[], default);
}

/// Everything stays but `ORIG_HEAD`, and objects that nothing refers to.
#[test]
fn local_changes_that_would_be_lost_are_refused() {
    for (path, content) in [("f", "changed\n"), ("dir/s", "in the way\n")] {
        for make in [diverged, behind] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = make(&dir.path().join("repo"), Format::Sha1);
            write(&repo, path, content);
            let other = copy(&repo, &dir.path().join("git"));
            assert!(!git_merge(&other.path, &["side"]).status.success());
            let before = State::take(&repo);
            let err = own_merge(&repo.path, "side", default).expect_err("refused");
            assert!(
                matches!(err, Error::Checkout(checkout::Error::LocalChanges(_))),
                "{err:?}"
            );
            let after = State::take(&repo);
            assert_eq!(after.snapshot, before.snapshot);
            assert_eq!(after.orig_head, Some(format!("{}\n", repo.id("main"))));
            assert!(repo.leftovers().is_empty());
        }
    }
}

#[test]
fn staged_changes_are_refused_for_a_merge_commit() {
    type Setup = fn(&Repo);
    let cases: [(Setup, &str); 5] = [
        (
            |repo| {
                write(repo, "same", "staged\n");
                repo.git(&["add", "same"]);
            },
            "same",
        ),
        // The same as the result of the merge.
        (
            |repo| {
                write(repo, "dir/s", "s\n");
                repo.git(&["add", "dir/s"]);
            },
            "dir/s",
        ),
        (
            |repo| {
                repo.git(&["rm", "--quiet", "--cached", "m"]);
            },
            "m",
        ),
        (
            |repo| {
                write(repo, "new", "n\n");
                repo.git(&["add", "--intent-to-add", "new"]);
            },
            "new",
        ),
        (
            |repo| {
                write(repo, "same", "staged\n");
                repo.git(&["add", "same"]);
                repo.git(&["update-index", "--assume-unchanged", "same"]);
            },
            "same",
        ),
    ];
    for (setup, path) in cases {
        match fails(diverged, &setup, "side", default) {
            Error::Staged { paths, .. } => assert_eq!(paths, [path]),
            other => panic!("{path}: {other:?}"),
        }
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = diverged(&dir.path().join("repo"), Format::Sha1);
        setup(&repo);
        let out = git_merge(&repo.path, &["side"]);
        assert!(!out.status.success(), "{path}: {out:?}");
    }
    // A fast-forward keeps what it does not touch.
    compare(behind, &cases[0].0, "side", &[], default);
}

#[test]
fn entries_marked_skip_worktree_are_refused() {
    let setup = |repo: &Repo| {
        repo.git(&["update-index", "--skip-worktree", "same"]);
    };
    for make in [diverged, behind] {
        let err = fails(make, &setup, "side", default);
        assert!(
            matches!(err, Error::Checkout(checkout::Error::Unsupported(_))),
            "{err:?}"
        );
    }
}

#[test]
fn a_linked_worktree_is_merged_into() {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let states = ["git", "own"].map(|name| {
            let repo = diverged(&dir.path().join(name).join("repo"), format);
            let linked = dir.path().join(name).join("linked");
            let path = linked.to_str().expect("UTF-8");
            repo.git(&["worktree", "add", "--quiet", "-b", "topic", path, "main"]);
            let linked = Repo {
                path: linked,
                git_dir: repo.git_dir.join("worktrees/linked"),
            };
            if name == "git" {
                let out = git_merge(&linked.path, &["side"]);
                assert!(out.status.success(), "{out:?}");
            } else {
                own_merge(&linked.path, "side", default).expect("merge");
            }
            let id = linked.id("HEAD");
            (
                State::take(&linked).without_id(&id),
                format!("{:#?}", git::reflogs(&repo.git_dir)).replace(&id, "<HEAD>"),
                commit_without_times(&linked),
                State::take(&repo).snapshot.worktree,
            )
        });
        assert_eq!(states[1], states[0]);
    }
}

// Refusals.

#[test]
fn settings_that_are_not_followed_are_refused() {
    let commit_only = [
        ("commit.gpgSign", "true", "commit.gpgSign"),
        ("merge.log", "true", "merge.log"),
        ("merge.log", "3", "merge.log"),
        ("merge.summary", "true", "merge.log"),
        ("i18n.commitEncoding", "latin1", "i18n.commitEncoding"),
        ("merge.renormalize", "true", "merge.renormalize"),
        ("merge.renormalize", "bogus", "merge.renormalize"),
        ("merge.conflictStyle", "bogus", "merge.conflictStyle"),
        ("merge.verbosity", "bogus", "merge.verbosity"),
        ("merge.renames", "bogus", "merge.renames"),
        ("merge.renameLimit", "bogus", "merge.renameLimit"),
        ("merge.renameLimit", "-2", "merge.renameLimit"),
        ("diff.algorithm", "patience", "diff.algorithm"),
        ("diff.default.binary", "true", "diff.default.binary"),
    ];
    for (key, value, what) in commit_only {
        refused(diverged, &config(key, value), default, what);
        compare(behind, &config(key, value), "side", &[], default);
    }
    for (key, value, what) in [
        ("branch.main.mergeOptions", "--no-ff", "mergeOptions"),
        ("merge.verifySignatures", "true", "merge.verifySignatures"),
        ("pull.twohead", "resolve", "pull.twohead"),
    ] {
        refused(diverged, &config(key, value), default, what);
        refused(behind, &config(key, value), default, what);
    }
    for (key, value) in [
        ("merge.log", "false"),
        ("merge.log", "0"),
        ("i18n.commitEncoding", "utf8"),
        ("i18n.commitEncoding", "UTF-8"),
        ("merge.conflictStyle", "zdiff3"),
        ("merge.directoryRenames", "bogus"),
        ("diff.algorithm", "MINIMAL"),
        ("merge.renames", "copies"),
        ("merge.renameLimit", "-1"),
        ("merge.branchdesc", "true"),
        ("pull.twohead", "ort"),
    ] {
        compare_commit(&config(key, value), "side", &[], default);
    }
    let skip: Configure = |p| p.skip_signing(true);
    compare_commit(
        &config("commit.gpgSign", "true"),
        "side",
        &["--no-gpg-sign"],
        skip,
    );
}

fn hook(repo: &Repo, event: &str) {
    write(repo, &format!(".git/hooks/{event}"), "#!/bin/sh\nexit 0\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = repo.git_dir.join("hooks").join(event);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
    }
}

#[test]
fn hooks_that_git_would_run_are_refused() {
    let skip: Configure = |p| p.skip_hooks(true);
    for (event, of_forward, of_nothing) in [
        ("reference-transaction", true, true),
        ("post-index-change", true, false),
        ("post-merge", true, false),
        ("pre-merge-commit", false, false),
        ("prepare-commit-msg", false, false),
        ("commit-msg", false, false),
    ] {
        let setup = |repo: &Repo| hook(repo, event);
        refused(diverged, &setup, default, event);
        compare_commit(&setup, "side", &[], skip);
        if of_forward {
            refused(behind, &setup, default, event);
        } else {
            compare(behind, &setup, "side", &[], default);
        }
        if of_nothing {
            let err = fails(diverged, &setup, "base", default);
            assert!(matches!(err, Error::Unsupported(_)), "{event}: {err:?}");
        } else {
            compare(diverged, &setup, "base", &[], default);
        }
    }
}

#[test]
fn operations_in_progress_and_other_histories_are_refused() {
    for name in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
        let setup = |repo: &Repo| {
            let id = format!("{}\n", repo.id("side"));
            std::fs::write(repo.git_dir.join(name), id).expect("write the file");
        };
        for make in [diverged, behind] {
            let err = fails(make, &setup, "side", default);
            assert!(
                matches!(
                    err,
                    Error::Checkout(checkout::Error::OperationInProgress(_))
                ),
                "{name}: {err:?}"
            );
        }
    }
    let grafts = |repo: &Repo| {
        let text = format!("{}\n", repo.id("side"));
        write(repo, ".git/info/grafts", &text);
    };
    refused(diverged, &grafts, default, "graft");
    let autostash = |repo: &Repo| write(repo, ".git/MERGE_AUTOSTASH", "");
    refused(diverged, &autostash, default, "MERGE_AUTOSTASH");
    let other_ref = |repo: &Repo| {
        repo.git(&["update-ref", "refs/other/h", "HEAD"]);
        repo.git(&["symbolic-ref", "HEAD", "refs/other/h"]);
    };
    refused(diverged, &other_ref, default, "not a branch");
    let dir = tempfile::tempdir().expect("create temporary directory");
    let bare = Repo::init(&dir.path().join("bare"), Format::Sha1, true);
    let err = own_merge(&bare.path, "side", default).expect_err("refused");
    assert!(
        matches!(err, Error::Checkout(checkout::Error::NoWorktree)),
        "{err:?}"
    );
}

#[test]
fn a_merge_commit_needs_a_message_and_an_identity() {
    for message in ["", " \n\t\n"] {
        let configure = |p: Prepare<'_>| -> Result<_, _> {
            p.message(message)
                .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        };
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = diverged(&dir.path().join("repo"), Format::Sha1);
        let before = (State::take(&repo), object_files(&repo));
        let result = configure(merge::prepare(&open(&repo.path), "side"));
        assert!(matches!(result, Err(Error::EmptyMessage)), "{result:?}");
        assert_eq!((State::take(&repo), object_files(&repo)), before);
    }
    let nul: Configure = |p| p.message("a\0b");
    refused(diverged, &nothing, nul, "NUL");
    // Without reflogs, nothing but the commit needs them.
    for key in ["user.name", "user.email"] {
        let setup = |repo: &Repo| {
            repo.git(&["config", "core.logAllRefUpdates", "false"]);
            std::fs::remove_dir_all(repo.git_dir.join("logs")).expect("remove the reflogs");
            repo.git(&["config", "--unset", key]);
        };
        let err = fails(diverged, &setup, "side", default);
        assert!(matches!(err, Error::Identity(_)), "{key}: {err:?}");
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = behind(&dir.path().join("repo"), Format::Sha1);
        setup(&repo);
        own_merge(&repo.path, "side", default).expect("a fast-forward needs none");
    }
}

#[test]
fn the_author_and_the_committer_may_differ() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = diverged(&dir.path().join("repo"), Format::Sha1);
    for (key, value) in [
        ("author.name", "An Author"),
        ("author.email", "author@example.com"),
        ("committer.name", "A Committer"),
    ] {
        repo.git(&["config", key, value]);
    }
    own_merge(&repo.path, "side", default).expect("merge");
    let commit = commit_without_times(&repo);
    assert!(commit.contains("\nauthor An Author <author@example.com>\n"));
    let committer = format!("\ncommitter A Committer <{}>\n", git::EMAIL);
    assert!(commit.contains(&committer), "{commit}");
}

const CHILD: &str = "GITPEROXIDE_TEST_MERGE";

/// Merge in the repository that the environment names, for
/// [`the_dates_of_the_environment_are_followed()`].
#[test]
fn in_a_process() {
    if let Some(repo) = std::env::var_os(CHILD) {
        own_merge(Path::new(&repo), "side", default).expect("merge");
    }
}

/// With them, even the ids of the commits are the same.
#[test]
fn the_dates_of_the_environment_are_followed() {
    let run = |cmd: &mut Command| {
        let out = cmd
            .env("GIT_AUTHOR_DATE", "@1700000000 +0530")
            .env("GIT_COMMITTER_DATE", "@1700000001 -0130")
            .output()
            .expect("run a process");
        assert!(out.status.success(), "{out:?}");
    };
    for make in [diverged, behind] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let theirs = make(&dir.path().join("git"), Format::Sha1);
        let ours = copy(&theirs, &dir.path().join("own"));
        let mut by_git = Command::new("git");
        git::isolate(&mut by_git);
        run(by_git
            .args(["merge", "--no-edit", "side"])
            .current_dir(&theirs.path));
        let mut by_own = Command::new(std::env::current_exe().expect("this program"));
        git::isolate(&mut by_own);
        run(by_own
            .args(["--exact", "in_a_process"])
            .env(CHILD, &ours.path));
        assert_eq!(ours.id("HEAD"), theirs.id("HEAD"));
        for log in ["logs/HEAD", "logs/refs/heads/main"] {
            let [ours, theirs] =
                [&ours, &theirs].map(|repo| std::fs::read_to_string(repo.git_dir.join(log)).ok());
            assert_eq!(ours, theirs, "{log}");
        }
    }
}

/// Without dates in the environment, the commit and the reflogs have the same one.
#[test]
fn the_date_is_that_of_the_merge() {
    let now = || {
        let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        since.expect("after 1970").as_secs()
    };
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = diverged(&dir.path().join("repo"), Format::Sha1);
    let before = now();
    own_merge(&repo.path, "side", default).expect("merge");
    let after = now();
    let commit = repo.git(&["cat-file", "commit", "HEAD"]);
    let logs = ["logs/HEAD", "logs/refs/heads/main"].map(|log| {
        let text = std::fs::read_to_string(repo.git_dir.join(log)).expect("a reflog");
        text.lines().last().expect("a line").to_owned()
    });
    let times: Vec<&str> = commit
        .lines()
        .filter(|line| line.starts_with("author ") || line.starts_with("committer "))
        .chain(
            logs.iter()
                .map(|line| line.split('\t').next().expect("a part")),
        )
        .map(|line| line.rsplit_once("> ").expect("a time").1)
        .collect();
    assert_eq!(times.len(), 4);
    assert!(times.iter().all(|time| time == &times[0]), "{times:?}");
    let seconds = times[0].split(' ').next().expect("seconds").parse::<u64>();
    assert!((before..=after).contains(&seconds.expect("a number")));
}

// Failures on the way.

fn soft_reset(repo: &Repo, to: &str) {
    let to = gix::ObjectId::from_hex(to.as_bytes()).expect("an id");
    reset::soft(&open(&repo.path), to)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("reset");
}

#[test]
fn locks_of_others_stop_the_merge_before_files_are_written() {
    for (lock, has_orig_head) in [
        ("HEAD.lock", false),
        ("refs/heads/main.lock", false),
        ("ORIG_HEAD.lock", false),
        ("index.lock", true),
    ] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = diverged(&dir.path().join("repo"), Format::Sha1);
        repo.git(&["config", "core.filesRefLockTimeout", "0"]);
        std::fs::write(repo.git_dir.join(lock), "").expect("write the lock");
        let before = State::take(&repo);
        let err = own_merge(&repo.path, "side", default).expect_err("locked");
        match (lock, &err) {
            ("HEAD.lock" | "refs/heads/main.lock", Error::Ref(_))
            | ("ORIG_HEAD.lock", Error::OrigHead(_))
            | ("index.lock", Error::Checkout(_)) => {}
            _ => panic!("{lock}: {err:?}"),
        }
        let after = State::take(&repo);
        assert_eq!(after.snapshot, before.snapshot, "{lock}");
        assert_eq!(after.orig_head.is_some(), has_orig_head, "{lock}");
        std::fs::remove_file(repo.git_dir.join(lock)).expect("remove the lock");
        assert!(repo.leftovers().is_empty(), "{lock}");
        own_merge(&repo.path, "side", default).expect("merge once it is not locked");
    }
}

#[test]
fn a_soft_reset_completes_a_merge_whose_refs_were_not_written() {
    let unborn = |path: &Path, format| {
        let repo = diverged(path, format);
        repo.git(&["switch", "--quiet", "--orphan", "unborn"]);
        repo
    };
    let cases: [(Make, &str); 3] = [(diverged, "main"), (behind, "main"), (unborn, "unborn")];
    for (make, branch) in cases {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = make(&dir.path().join("repo"), Format::Sha1);
        let old = repo.git(&["for-each-ref", "refs/heads"]);
        let log = repo.git_dir.join("logs/refs/heads").join(branch);
        std::fs::create_dir_all(log.parent().expect("a parent")).expect("create directories");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("create the reflog");
        let writable = std::fs::metadata(&log).expect("metadata").permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&log, read_only).expect("make it read-only");
        let result = own_merge(&repo.path, "side", default);
        std::fs::set_permissions(&log, writable).expect("make it writable");
        let new = match result {
            Err(Error::NotUpdated { new, .. }) => new.to_string(),
            // Files are writable to some users whatever their permissions.
            Ok(_) => return,
            other => panic!("{other:?}"),
        };
        assert_eq!(repo.git(&["for-each-ref", "refs/heads"]), old);
        if make(&dir.path().join("other"), Format::Sha1).id("side") != new {
            let again = own_merge(&repo.path, "side", default);
            assert!(matches!(again, Err(Error::Staged { .. })), "{again:?}");
        }
        soft_reset(&repo, &new);
        assert_eq!(repo.id(branch), new);
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
        git::fsck(&repo.path);
    }
}

/// The index and the refs stay, and so do the files that were written.
#[cfg(unix)]
#[test]
fn files_that_cannot_be_written_fail_the_merge() {
    use std::os::unix::fs::PermissionsExt;

    for make in [diverged, behind] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = make(&dir.path().join("repo"), Format::Sha1);
        let old = repo.id("HEAD");
        let locked = repo.path.join("dir");
        std::fs::create_dir(&locked).expect("create a directory");
        let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode));
        mode(0o555).expect("chmod");
        let result = own_merge(&repo.path, "side", default);
        mode(0o755).expect("chmod");
        match result {
            Err(Error::Checkout(checkout::Error::Write { failed, .. })) => {
                assert_eq!(failed.len(), 1, "{failed:?}");
            }
            // To some users, they are writable whatever their permissions.
            Ok(_) => return,
            other => panic!("{other:?}"),
        }
        assert_eq!(repo.id("HEAD"), old);
        assert_eq!(repo.git(&["diff", "--name-only"]), "f");
        let again = own_merge(&repo.path, "side", default);
        assert!(
            matches!(
                again,
                Err(Error::Checkout(checkout::Error::LocalChanges(_)))
            ),
            "{again:?}"
        );
        repo.git(&["restore", "f"]);
        own_merge(&repo.path, "side", default).expect("merge");
    }
}

#[test]
fn an_interrupted_merge_changes_nothing() {
    for make in [diverged, behind] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = make(&dir.path().join("repo"), Format::Sha1);
        let before = State::take(&repo);
        let result = merge::prepare(&open(&repo.path), "side")
            .execute(&mut gix::progress::Discard, &AtomicBool::new(true));
        assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
        assert_eq!(State::take(&repo).snapshot, before.snapshot);
        assert!(repo.leftovers().is_empty());
    }
}

// Objects.

#[test]
fn objects_of_an_alternate_are_merged() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let source = diverged(&dir.path().join("source"), Format::Sha1);
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    let objects = source.git_dir.join("objects");
    let line = objects.to_str().expect("UTF-8").replace('\\', "/") + "\n";
    std::fs::write(repo.git_dir.join("objects/info/alternates"), line).expect("write");
    for branch in ["main", "side"] {
        let id = source.id(branch);
        repo.git(&["update-ref", &format!("refs/heads/{branch}"), &id]);
    }
    repo.git(&["reset", "--quiet", "--hard", "main"]);
    let before = object_files(&source);
    own_merge(&repo.path, "side", default).expect("merge");
    own_merge(&source.path, "side", default).expect("merge");
    assert_eq!(
        repo.git(&["ls-tree", "-r", "HEAD"]),
        source.git(&["ls-tree", "-r", "HEAD"])
    );
    assert!(object_files(&source).len() > before.len());
    git::fsck(&repo.path);
}

#[test]
fn only_objects_of_the_merge_commit_are_written() {
    for format in Format::ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        // Two merge bases, whose own merge has files that the result does not have.
        let text = |changed: &[(usize, &str)]| numbers(30, changed);
        let repo = build(
            &dir.path().join("repo"),
            format,
            &[
                ("base", &[], files(&[("f", &text(&[]))])),
                ("a", &[0], files(&[("f", &text(&[(1, "a")]))])),
                ("b", &[0], files(&[("f", &text(&[(30, "b")]))])),
                (
                    "main",
                    &[1, 2],
                    files(&[("f", &text(&[(1, "a"), (30, "b"), (10, "m")]))]),
                ),
                (
                    "side",
                    &[2, 1],
                    files(&[("f", &text(&[(1, "a"), (30, "b"), (20, "s")]))]),
                ),
            ],
        );
        let before = object_files(&repo);
        own_merge(&repo.path, "side", default).expect("merge");
        assert_eq!(
            read(&repo, "f"),
            text(&[(1, "a"), (30, "b"), (10, "m"), (20, "s")])
        );
        git::fsck(&repo.path);
        // The file, its tree and the commit.
        assert_eq!(object_files(&repo).difference(&before).count(), 3);
    }
}

#[test]
fn objects_in_memory_are_neither_found_nor_referred_to() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = diverged(&dir.path().join("repo"), Format::Sha1);
    let own = open(&repo.path).with_object_memory();
    let side = own
        .find_commit(gix::ObjectId::from_hex(repo.id("side").as_bytes()).expect("an id"))
        .expect("the commit");
    let in_memory = own
        .write_object(&gix::objs::Commit {
            message: "in memory".into(),
            ..side.decode().expect("a commit").try_into().expect("owned")
        })
        .expect("write to memory")
        .detach();
    let result = merge::prepare(&own, in_memory.to_string())
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false));
    assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
    merge::prepare(&own, "side")
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("merge");
    git::fsck(&repo.path);
}

/// A blob that the checkout needs is missing, as in a partial clone.
#[test]
fn missing_files_stop_the_merge_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = diverged(&dir.path().join("repo"), Format::Sha1);
    repo.remove_object(&repo.id("side:dir/s"));
    let before = (State::take(&repo), object_files(&repo));
    let err = own_merge(&repo.path, "side", default).expect_err("an object is missing");
    assert!(matches!(err, Error::Objects(_)), "{err:?}");
    assert_eq!((State::take(&repo), object_files(&repo)), before);
}

// Filters.

/// git gives a filter process the commit only for a fast-forward, and never the branch.
#[test]
fn filters_are_asked_as_git_asks_them() {
    let program = git::shell_path(Path::new(env!("CARGO_BIN_EXE_gitperoxide-filter")));
    for kind in ["forward", "commit", "initial"] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let attributes = (".gitattributes", "f filter=x\n");
        let repo = build(
            &dir.path().join("git"),
            Format::Sha1,
            &[
                ("base", &[], files(&[attributes, ("f", "1\n")])),
                ("main", &[0], files(&[attributes, ("f", "1\n"), ("m", "")])),
                ("side", &[0], files(&[attributes, ("f", "2\n")])),
            ],
        );
        match kind {
            "forward" => {
                repo.git(&["reset", "--quiet", "--hard", "base"]);
            }
            "initial" => {
                repo.git(&["rm", "-r", "--quiet", "."]);
                repo.git(&["symbolic-ref", "HEAD", "refs/heads/fresh"]);
            }
            _ => {}
        }
        let own = copy(&repo, &dir.path().join("own"));
        let logs = [&repo, &own].map(|repo| {
            // Without this, the file would have to be cleaned to see that it did not change.
            if kind != "initial" {
                let earlier = SystemTime::now() - Duration::from_secs(60);
                std::fs::File::options()
                    .write(true)
                    .open(repo.path.join("f"))
                    .and_then(|file| file.set_modified(earlier))
                    .expect("set the time of the file");
                repo.git(&["update-index", "--refresh"]);
            }
            let log = repo.path.with_extension("log");
            let driver = format!("'{program}' process --log '{}'", git::shell_path(&log));
            repo.git(&["config", "filter.x.process", &driver]);
            repo.git(&["config", "filter.x.required", "true"]);
            if std::ptr::eq(repo, &own) {
                let refused = own_merge(&repo.path, "side", default);
                assert!(
                    matches!(
                        refused,
                        Err(Error::Checkout(checkout::Error::Unsupported(_)))
                    ),
                    "{refused:?}"
                );
                own_merge(&repo.path, "side", |p| p.run_filters(true)).expect("merge");
            } else {
                let out = git_merge(&repo.path, &["side"]);
                assert!(out.status.success(), "{out:?}");
            }
            let asked: Vec<String> = std::fs::read_to_string(log)
                .expect("read the log")
                .lines()
                .filter(|line| line.contains("smudge") && line.contains("blob="))
                .map(str::to_owned)
                .collect();
            (asked, read(repo, "f"))
        });
        assert_eq!(logs[1], logs[0], "{kind}");
        assert_eq!(logs[0].0.len(), 1, "{kind}: {:?}", logs[0]);
        assert_eq!(
            logs[0].0[0].contains("treeish="),
            kind == "forward",
            "{kind}"
        );
    }
}
