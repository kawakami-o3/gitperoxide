//! Resets compared with `git reset --soft`, `--mixed --no-refresh` and `--hard`, each run in a
//! repository made the same way.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use gitperoxide::reset::{self, Error, Outcome, Target};
use gitperoxide::{checkout, gix, index};
use gitperoxide_testsuite::driver::open;
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, EntryKind, Format, ReflogLine};
use gitperoxide_testsuite::snapshot::{self, Snapshot};

use EntryKind::File;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Soft,
    Mixed,
    Hard,
}

use Kind::{Hard, Mixed, Soft};

const ALL: &[Kind] = &[Soft, Mixed, Hard];

/// What a reset changes.
#[derive(Debug, PartialEq, Eq)]
struct State {
    snapshot: Snapshot,
    /// The lines of all reflogs, without identities and times.
    reflogs: Vec<ReflogLine>,
    orig_head: Option<String>,
    /// The names in the git directory, and in directories such as `sequencer`.
    files: Vec<String>,
    /// The entries whose metadata is not that of their file.
    stale: Vec<String>,
}

impl State {
    fn take(repo: &Path, kind: Kind) -> State {
        // With Hard, what is written gets new metadata, which tells nothing.
        let stale = if kind == Hard {
            Vec::new()
        } else {
            snapshot::stat_mismatches(repo)
                .into_iter()
                .filter_map(|line| line.split(": index").next().map(str::to_owned))
                .collect()
        };
        let git_dir = repo.join(".git");
        let mut files = snapshot::git_dir(repo).files;
        files.sort();
        State {
            snapshot: Snapshot::take(repo),
            reflogs: git::reflogs(&git_dir),
            orig_head: std::fs::read_to_string(git_dir.join("ORIG_HEAD")).ok(),
            files,
            stale,
        }
    }
}

fn git_reset(repo: &Path, kind: Kind, target: &str) -> std::process::Output {
    let mut args = vec!["reset", "--quiet"];
    args.extend_from_slice(match kind {
        Soft => &["--soft"],
        Mixed => &["--mixed", "--no-refresh"],
        Hard => &["--hard"],
    });
    // It is the default, and git does not accept the name of an unborn `HEAD`.
    if target != "HEAD" {
        args.push(target);
    }
    git::output(repo, &args)
}

/// Reset with gitperoxide: `target` is `HEAD` or an id.
fn own_reset(
    repo: &Path,
    kind: Kind,
    target: &str,
    configure: impl FnOnce(reset::Prepare<'_>) -> reset::Prepare<'_>,
) -> Result<Outcome, Error> {
    let repo = open(repo);
    let target = if target == "HEAD" {
        Target::Head
    } else {
        gix::ObjectId::from_hex(target.as_bytes())
            .expect("an id")
            .into()
    };
    let prepare = match kind {
        Soft => reset::soft(&repo, target),
        Mixed => reset::mixed(&repo, target),
        Hard => reset::hard(&repo, target),
    };
    configure(prepare).execute(&mut gix::progress::Discard, &AtomicBool::new(false))
}

/// The id that `rev` names, or `HEAD` as it is, for which git writes another reflog line.
fn named(repo: &Repo, rev: &str) -> String {
    if rev == "HEAD" {
        rev.to_owned()
    } else {
        repo.id(rev)
    }
}

/// Reset to `target` in repositories made by `setup`, with each of `kinds`, and check that git and
/// gitperoxide both succeed or both fail, as `succeeds` says, and leave the same.
#[track_caller]
fn compare(setup: impl Fn(&Repo), kinds: &[Kind], target: &str, succeeds: bool) {
    for format in Format::ALL {
        for &kind in kinds {
            let what = format!("{} {kind:?} {target}", format.as_str());
            let dir = tempfile::tempdir().expect("create temporary directory");
            let [theirs, ours] = ["git", "own"].map(|name| {
                let repo = Repo::init(&dir.path().join(name), format, false);
                base(&repo);
                setup(&repo);
                repo
            });
            let out = git_reset(&theirs.path, kind, &named(&theirs, target));
            assert_eq!(out.status.success(), succeeds, "{what}: {out:?}");
            let old = git::rev_parse(&ours.path, "HEAD");
            let before = (!succeeds).then(|| State::take(&ours.path, kind));
            let result = own_reset(&ours.path, kind, &named(&ours, target), |prepare| prepare);
            assert_eq!(result.is_ok(), succeeds, "{what}: {result:?}");
            let state = State::take(&ours.path, kind);
            assert_eq!(state, State::take(&theirs.path, kind), "{what}");
            if let Some(before) = before {
                assert_eq!(state, before, "{what}: nothing changed");
            }
            if let Ok(outcome) = result {
                let new = git::rev_parse(&ours.path, "HEAD");
                let shown = |id: Option<gix::ObjectId>| id.map(|id| id.to_string());
                assert_eq!((shown(outcome.old), shown(outcome.new)), (old, new));
                assert_eq!(outcome.checkout.is_some(), kind == Hard, "{what}");
            }
            assert!(ours.leftovers().is_empty(), "{what}");
        }
    }
}

/// `main` checked out at the second of three commits, with the tag `v1` at the first and `later` at
/// the third, which has a directory in place of the file `d`.
fn base(repo: &Repo) {
    let first = [(File, "f", "1\n"), (File, "dir/x", "1\n"), (File, "o", "")];
    let second = [
        (File, "f", "2\n"),
        (File, "dir/x", "1\n"),
        (File, "gone", "g\n"),
        (File, "d", "file\n"),
        (File, "same", "s\n"),
    ];
    let third = [
        (File, "f", "3\n"),
        (File, "dir/x", "3\n"),
        (File, "d/x", "under\n"),
        (File, "new", "n\n"),
        (File, "same", "s\n"),
    ];
    let mut parent: Option<String> = None;
    for (branch, tree) in [
        ("earlier", &first[..]),
        ("main", &second[..]),
        ("later", &third[..]),
    ] {
        let tree = git::tree(&repo.path, tree);
        let parents: Vec<&str> = parent.as_deref().into_iter().collect();
        let commit = git::commit_tree(&repo.path, &tree, &parents, branch);
        repo.git(&["update-ref", &format!("refs/heads/{branch}"), &commit]);
        parent = Some(commit);
    }
    repo.git(&["tag", "-a", "-m", "v1", "v1", "earlier"]);
    repo.git(&["checkout", "--quiet", "--force", "main"]);
}

fn write(repo: &Repo, path: &str, content: &str) {
    let path = repo.path.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
    std::fs::write(path, content).expect("write the file");
}

fn remove(repo: &Repo, path: &str) {
    std::fs::remove_file(repo.path.join(path)).expect("remove the file");
}

/// Changes in the index and the worktree, and files that are not tracked.
fn dirty(repo: &Repo) {
    write(repo, "dir/x", "staged\n");
    write(repo, "added", "staged\n");
    repo.git(&["add", "dir/x", "added"]);
    write(repo, "f", "changed in the worktree\n");
    remove(repo, "gone");
    write(repo, "untracked", "u\n");
    write(repo, "new", "in the way\n");
}

fn detach(repo: &Repo) {
    repo.git(&["checkout", "--quiet", "--detach"]);
}

/// `HEAD` at a branch that does not exist, with the index and the worktree as they are.
fn unborn(repo: &Repo) {
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/some/fresh"]);
}

const TARGETS: [&str; 5] = ["HEAD", "main", "later", "earlier", "v1"];

#[test]
fn a_branch_is_moved() {
    for target in TARGETS {
        compare(|_| {}, ALL, target, true);
    }
}

#[test]
fn changes_are_kept_as_far_as_the_kind_says() {
    for target in TARGETS {
        compare(dirty, ALL, target, true);
    }
}

#[test]
fn a_detached_head_is_moved() {
    for target in TARGETS {
        let setup = |repo: &Repo| {
            detach(repo);
            dirty(repo);
        };
        compare(setup, ALL, target, true);
    }
}

#[test]
fn an_unborn_branch_is_created_or_emptied() {
    for target in ["HEAD", "later", "v1"] {
        compare(unborn, ALL, target, true);
        let with_orig_head = |repo: &Repo| {
            repo.git(&["update-ref", "ORIG_HEAD", "main"]);
            dirty(repo);
            unborn(repo);
        };
        compare(with_orig_head, ALL, target, true);
    }
}

#[test]
fn what_is_no_commit_is_refused() {
    let blob = |repo: &Repo| {
        let blob = git::blob(&repo.path, b"a blob");
        repo.git(&["update-ref", "refs/tags/blob", &blob]);
    };
    compare(blob, ALL, "blob", false);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    for kind in ALL {
        let missing = "1".repeat(40);
        let result = own_reset(&repo.path, *kind, &missing, |prepare| prepare);
        assert!(
            matches!(result, Err(Error::Checkout(checkout::Error::NotACommit(_)))),
            "{result:?}"
        );
    }
}

/// `core.logAllRefUpdates` decides about the reflog of `ORIG_HEAD` too.
#[test]
fn reflogs_are_written_as_the_configuration_says() {
    for value in ["always", "false", "true"] {
        for target in ["HEAD", "later"] {
            let setup = |repo: &Repo| {
                repo.git(&["config", "core.logAllRefUpdates", value]);
                if value == "false" {
                    std::fs::remove_file(repo.git_dir.join("logs/HEAD")).expect("remove");
                }
            };
            compare(setup, &[Soft, Hard], target, true);
            // The value of `ORIG_HEAD` does not change the second time.
            let twice = |repo: &Repo| {
                setup(repo);
                repo.git(&["update-ref", "ORIG_HEAD", "main"]);
            };
            compare(twice, &[Mixed], target, true);
        }
    }
}

// Operations in progress.

/// Two commits on `side`, from `earlier`, that conflict with `main`.
fn side(repo: &Repo) {
    let mut parent = repo.id("earlier");
    for content in ["a\n", "b\n"] {
        let tree = git::tree(&repo.path, &[(File, "f", content), (File, "s", content)]);
        parent = git::commit_tree(&repo.path, &tree, &[&parent], content);
    }
    repo.git(&["update-ref", "refs/heads/side", &parent]);
}

/// Run git, which stops at a conflict.
fn conflict(repo: &Repo, args: &[&str]) {
    let out = git::output(&repo.path, args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
}

fn merging(repo: &Repo) {
    side(repo);
    // For `MERGE_RR`.
    repo.git(&["config", "rerere.enabled", "true"]);
    conflict(repo, &["merge", "side"]);
}

#[test]
fn a_merge_is_given_up() {
    for target in ["HEAD", "later"] {
        compare(merging, &[Mixed, Hard], target, true);
        compare(merging, &[Soft], target, false);
    }
    let resolved = |repo: &Repo| {
        merging(repo);
        repo.git(&["add", "--all"]);
    };
    compare(resolved, &[Mixed, Hard], "HEAD", true);
    compare(resolved, &[Soft], "HEAD", false);
    let squash = |repo: &Repo| {
        side(repo);
        conflict(repo, &["merge", "--squash", "side"]);
        repo.git(&["add", "--all"]);
    };
    compare(squash, ALL, "HEAD", true);
}

#[test]
fn a_soft_reset_is_refused_in_a_merge() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    merging(&repo);
    let result = own_reset(&repo.path, Soft, "HEAD", |prepare| prepare);
    assert!(matches!(result, Err(Error::SoftInMerge)), "{result:?}");
}

/// Check resets of a cherry-pick that stopped at a conflict, before and after it is resolved.
#[track_caller]
fn compare_cherry_pick(picking: impl Fn(&Repo)) {
    compare(&picking, &[Mixed, Hard], "HEAD", true);
    compare(&picking, &[Soft], "HEAD", false);
    let resolved = |repo: &Repo| {
        picking(repo);
        repo.git(&["add", "--all"]);
    };
    compare(resolved, &[Soft, Hard], "later", true);
}

#[test]
fn a_cherry_pick_is_given_up() {
    compare_cherry_pick(|repo| {
        side(repo);
        conflict(repo, &["cherry-pick", "side"]);
    });
}

fn first_of_two(repo: &Repo) {
    side(repo);
    conflict(repo, &["cherry-pick", "earlier..side"]);
    assert!(repo.git_dir.join("sequencer/todo").is_file());
}

/// What is left to pick stays.
#[test]
fn the_first_of_two_picks_is_given_up() {
    compare_cherry_pick(first_of_two);
}

/// Nothing is left to pick after it.
#[test]
fn the_last_of_two_picks_is_given_up() {
    compare_cherry_pick(|repo| {
        first_of_two(repo);
        write(repo, "f", "resolved\n");
        repo.git(&["add", "--all"]);
        let args = ["-c", "core.editor=true", "cherry-pick", "--continue"];
        conflict(repo, &args);
        assert!(repo.git_dir.join("sequencer/todo").is_file());
    });
}

#[test]
fn a_revert_is_given_up() {
    let reverting = |repo: &Repo| {
        repo.git(&["checkout", "--quiet", "later"]);
        conflict(repo, &["revert", "main"]);
    };
    compare(reverting, &[Mixed, Hard], "HEAD", true);
    let resolved = |repo: &Repo| {
        reverting(repo);
        repo.git(&["add", "--all"]);
    };
    compare(resolved, ALL, "main", true);
}

/// `HEAD` is detached at the commit onto which git rebases.
#[test]
fn a_rebase_stays_in_progress() {
    let rebasing = |repo: &Repo| {
        side(repo);
        repo.git(&["checkout", "--quiet", "side"]);
        conflict(repo, &["rebase", "main"]);
        assert!(repo.git_dir.join("rebase-merge").is_dir());
    };
    compare(rebasing, &[Mixed, Hard], "HEAD", true);
    let resolved = |repo: &Repo| {
        rebasing(repo);
        repo.git(&["add", "--all"]);
    };
    compare(resolved, &[Soft], "later", true);
}

/// `git am` and `git bisect` have files that git leaves alone.
#[test]
fn applying_patches_and_bisecting_go_on() {
    let bisecting = |repo: &Repo| {
        repo.git(&["bisect", "start", "later", "earlier"]);
        assert!(repo.git_dir.join("BISECT_START").is_file());
    };
    compare(bisecting, ALL, "later", true);
    let applying = |repo: &Repo| {
        side(repo);
        repo.git(&[
            "format-patch",
            "--quiet",
            "--output=.git/patch",
            "-1",
            "side",
        ]);
        let out = git::output(&repo.path, &["am", ".git/patch"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(repo.git_dir.join("rebase-apply").is_dir());
    };
    compare(applying, ALL, "HEAD", true);
}

/// It could lead anywhere.
#[cfg(unix)]
#[test]
fn a_linked_sequencer_stays() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    side(&repo);
    conflict(&repo, &["cherry-pick", "side"]);
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("create a directory");
    std::fs::write(elsewhere.join("todo"), "pick 1 a\n").expect("write");
    std::os::unix::fs::symlink(&elsewhere, repo.git_dir.join("sequencer")).expect("link");
    own_reset(&repo.path, Hard, "HEAD", |prepare| prepare).expect("reset");
    assert!(!repo.git_dir.join("CHERRY_PICK_HEAD").exists());
    assert!(repo.git_dir.join("sequencer/todo").is_file());
}

/// git makes a stash entry of it.
#[test]
fn an_autostash_is_refused() {
    for kind in ALL {
        check_unsupported(
            |repo| {
                write(
                    repo,
                    ".git/MERGE_AUTOSTASH",
                    &format!("{}\n", repo.id("HEAD")),
                )
            },
            *kind,
            "MERGE_AUTOSTASH",
        );
    }
}

/// Check that a reset to `later` fails with [`Error::Unsupported`] that has `message`, and changes
/// nothing.
#[track_caller]
fn check_unsupported(setup: impl Fn(&Repo), kind: Kind, message: &str) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    setup(&repo);
    let before = State::take(&repo.path, Mixed);
    let result = own_reset(&repo.path, kind, &repo.id("later"), |prepare| prepare);
    assert!(
        matches!(&result, Err(Error::Unsupported(what)) if what.contains(message)),
        "{kind:?} {message}: {result:?}"
    );
    assert_eq!(State::take(&repo.path, Mixed), before, "{kind:?} {message}");
}

// The index.

/// Marks stay with entries that do not change, and skip-worktree with those that do.
#[test]
fn a_mixed_reset_keeps_marks_as_git_does() {
    for target in ["HEAD", "later", "earlier"] {
        for mark in ["--assume-unchanged", "--skip-worktree"] {
            let setup = |repo: &Repo| {
                write(repo, "f", "staged\n");
                repo.git(&["add", "f"]);
                repo.git(&["update-index", mark, "f", "dir/x", "gone", "same"]);
            };
            compare(setup, &[Soft, Mixed], target, true);
        }
    }
}

#[test]
fn a_mixed_reset_drops_intent_to_add() {
    for target in ["HEAD", "later"] {
        let setup = |repo: &Repo| {
            write(repo, "new", "content\n");
            write(repo, "other", "content\n");
            repo.git(&["add", "--intent-to-add", "new", "other"]);
        };
        compare(setup, ALL, target, true);
    }
}

/// git leaves the entry as it is, so that the index does not have what the commit has.
#[test]
fn intent_to_add_is_replaced_by_an_empty_file() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let [theirs, ours] = ["git", "own"].map(|name| {
        let repo = Repo::init(&dir.path().join(name), Format::Sha1, false);
        base(&repo);
        write(&repo, "o", "content\n");
        repo.git(&["add", "--intent-to-add", "o"]);
        repo
    });
    let target = ours.id("earlier");
    assert!(git_reset(&theirs.path, Mixed, &target).status.success());
    own_reset(&ours.path, Mixed, &target, |prepare| prepare).expect("reset");
    assert_eq!(Snapshot::take(&theirs.path).intent_to_add, ["o"]);
    assert_eq!(Snapshot::take(&ours.path).intent_to_add, [""; 0]);
    assert_eq!(ours.git(&["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn modes_are_reset() {
    let setup = |repo: &Repo| {
        let tree = git::tree(
            &repo.path,
            &[
                (EntryKind::Executable, "f", "2\n"),
                (EntryKind::Symlink, "same", "f"),
            ],
        );
        let commit = git::commit_tree(&repo.path, &tree, &[], "modes");
        repo.git(&["update-ref", "refs/heads/modes", &commit]);
    };
    compare(setup, ALL, "modes", true);
}

#[test]
fn submodules_are_reset_in_the_index() {
    let setup = |repo: &Repo| {
        let commits = [repo.id("earlier"), repo.id("later")];
        for (branch, commit) in ["with-a", "with-b"].iter().zip(&commits) {
            let entries = [
                (File, "f", "2\n"),
                (EntryKind::Submodule, "sub", commit.as_str()),
                (EntryKind::Submodule, branch, commit.as_str()),
            ];
            let tree = git::tree(&repo.path, &entries);
            let commit = git::commit_tree(&repo.path, &tree, &[], branch);
            repo.git(&["update-ref", &format!("refs/heads/{branch}"), &commit]);
        }
        repo.git(&["checkout", "--quiet", "with-a"]);
    };
    for target in ["with-b", "main"] {
        compare(setup, ALL, target, true);
    }
}

/// `git reset` compares the files with their new entries, which `git status` does later.
#[test]
fn a_mixed_reset_leaves_the_comparison_of_files_to_others() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let [theirs, ours] = ["git", "own"].map(|name| {
        let repo = Repo::init(&dir.path().join(name), Format::Sha1, false);
        base(&repo);
        // What `later` has in `f`, but not in `dir/x`.
        write(&repo, "f", "3\n");
        repo
    });
    let later = ours.id("later");
    let out = git::output(&theirs.path, &["reset", "--quiet", "--mixed", &later]);
    assert!(out.status.success(), "{out:?}");
    own_reset(&ours.path, Mixed, &later, |prepare| prepare).expect("reset");
    let changed = ["d/x", "dir/x", "new"].join("\n");
    assert_eq!(theirs.git(&["diff-files", "--name-only"]), changed);
    let changed = ["d/x", "dir/x", "f", "new"].join("\n");
    assert_eq!(ours.git(&["diff-files", "--name-only"]), changed);
    let [theirs, ours] = [&theirs, &ours].map(|repo| Snapshot::take(&repo.path).status);
    assert_eq!(ours, theirs);
}

fn set_modified(path: &Path, time: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time))
        .expect("set the modification time");
}

/// A change that only the time of the index tells must still be found once the index has a later
/// time.
#[test]
fn a_change_as_old_as_the_index_is_still_found() {
    let setup = |repo: &Repo| {
        repo.git(&["config", "core.trustctime", "false"]);
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        set_modified(&repo.path.join("same"), time);
        repo.git(&["update-index", "--refresh"]);
        write(repo, "same", "t\n");
        set_modified(&repo.path.join("same"), time);
        set_modified(&repo.git_dir.join("index"), time);
        assert_eq!(repo.git(&["diff-files", "--name-only"]), "same");
    };
    for format in Format::ALL {
        for target in ["HEAD", "later"] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = Repo::init(&dir.path().join("repo"), format, false);
            base(&repo);
            setup(&repo);
            let target = named(&repo, target);
            own_reset(&repo.path, Mixed, &target, |prepare| prepare).expect("reset");
            let status = Snapshot::take(&repo.path).status;
            assert!(status.contains(" same\n"), "{status}");
        }
    }
    // Not with `HEAD`: git writes the index although nothing changes, and records other metadata.
    compare(setup, &[Mixed], "later", true);
    compare(setup, &[Hard], "HEAD", true);
}

// Settings and hooks.

#[test]
fn a_bare_repository_allows_only_soft() {
    for format in Format::ALL {
        for kind in ALL {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let runs = ["git", "own"].map(|name| {
                let repo = Repo::init(&dir.path().join(name), format, true);
                repo.commit("refs/heads/main", "c1");
                let first = repo.id("main");
                repo.commit("refs/heads/main", "c2");
                let success = if name == "git" {
                    git_reset(&repo.path, *kind, &first).status.success()
                } else {
                    let result = own_reset(&repo.path, *kind, &first, |prepare| prepare);
                    if *kind != Soft {
                        let no_worktree =
                            matches!(result, Err(Error::Checkout(checkout::Error::NoWorktree)));
                        assert!(no_worktree, "{result:?}");
                    }
                    result.is_ok()
                };
                let state = (
                    git::refs(&repo.path),
                    git::reflogs(&repo.git_dir),
                    std::fs::read_to_string(repo.git_dir.join("ORIG_HEAD")).ok(),
                );
                (success, state)
            });
            assert_eq!(runs[0].0, *kind == Soft, "{kind:?}");
            assert_eq!(runs[0], runs[1], "{kind:?}");
        }
    }
}

#[test]
fn a_linked_worktree_has_its_own_state() {
    for kind in ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let runs = ["git", "own"].map(|name| {
            let repo = Repo::init(&dir.path().join(name), Format::Sha1, false);
            base(&repo);
            side(&repo);
            repo.git(&["branch", "linked", "main"]);
            repo.git(&["worktree", "add", "--quiet", "linked", "linked"]);
            let linked = Repo {
                path: repo.path.join("linked"),
                git_dir: repo.git_dir.join("worktrees/linked"),
            };
            conflict(&linked, &["cherry-pick", "side"]);
            linked.git(&["add", "--all"]);
            let target = linked.id("later");
            if name == "git" {
                let out = git_reset(&linked.path, *kind, &target);
                assert!(out.status.success(), "{out:?}");
            } else {
                own_reset(&linked.path, *kind, &target, |prepare| prepare).expect("reset");
            }
            let mut files = snapshot::git_dir(&linked.path).files;
            files.sort();
            (
                Snapshot::take(&linked.path),
                git::reflogs(&repo.git_dir),
                git::reflogs(&linked.git_dir),
                files,
            )
        });
        assert_eq!(runs[0], runs[1], "{kind:?}");
    }
}

#[test]
fn hooks_are_refused_unless_they_are_skipped() {
    let hook = |repo: &Repo, event: &str| {
        write(repo, &format!(".git/hooks/{event}"), "#!/bin/sh\nexit 0\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = repo.git_dir.join("hooks").join(event);
            std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).expect("executable");
        }
    };
    for (event, kinds) in [
        ("reference-transaction", ALL),
        ("post-index-change", &[Mixed, Hard]),
    ] {
        for kind in ALL {
            if kinds.contains(kind) {
                check_unsupported(|repo| hook(repo, event), *kind, event);
            }
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
            base(&repo);
            hook(&repo, event);
            let later = repo.id("later");
            let skip = kinds.contains(kind);
            own_reset(&repo.path, *kind, &later, |prepare| {
                prepare.skip_hooks(skip)
            })
            .expect("reset");
            assert_eq!(repo.id("main"), later);
        }
    }
}

#[test]
fn settings_that_are_not_supported_are_refused() {
    let set = |key: &'static str, value: &'static str| {
        move |repo: &Repo| {
            repo.git(&["config", key, value]);
        }
    };
    for kind in ALL {
        check_unsupported(
            set("core.sharedRepository", "group"),
            *kind,
            "core.sharedRepository",
        );
        // git fails too.
        check_unsupported(
            set("submodule.recurse", "bogus"),
            *kind,
            "submodule.recurse",
        );
        check_unsupported(set("user.name", "<>"), *kind, "committer name");
        check_unsupported(
            |repo| {
                repo.git(&["update-ref", "refs/other/main", "main"]);
                std::fs::write(repo.git_dir.join("HEAD"), "ref: refs/other/main\n")
                    .expect("write HEAD");
            },
            *kind,
            "refs/other/main",
        );
        check_unsupported(
            |repo| {
                repo.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
                repo.git(&["symbolic-ref", "HEAD", "refs/heads/alias"]);
            },
            *kind,
            "symbolic ref",
        );
    }
    // A soft reset neither reads nor writes the index and the files.
    compare(set("core.sparseCheckout", "true"), &[Soft], "later", true);
    for kind in [Mixed, Hard] {
        check_unsupported(
            set("core.sparseCheckout", "true"),
            kind,
            "core.sparseCheckout",
        );
    }
}

// Failures on the way.

#[test]
fn a_locked_ref_stops_the_reset_before_anything_changes() {
    for (detached, lock) in [
        (false, "refs/heads/main.lock"),
        (false, "HEAD.lock"),
        (true, "HEAD.lock"),
    ] {
        for kind in ALL {
            // To another commit, and to the same one.
            for target in ["later", "HEAD"] {
                let dir = tempfile::tempdir().expect("create temporary directory");
                let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
                base(&repo);
                if detached {
                    detach(&repo);
                }
                dirty(&repo);
                std::fs::write(repo.git_dir.join(lock), "").expect("write the lock");
                let before = State::take(&repo.path, Mixed);
                let target = named(&repo, target);
                let result = own_reset(&repo.path, *kind, &target, |prepare| prepare);
                assert!(matches!(result, Err(Error::Ref(_))), "{result:?}");
                assert_eq!(State::take(&repo.path, Mixed), before, "{kind:?} {target}");
            }
        }
    }
}

/// git resets the index first.
#[test]
fn git_finds_a_locked_ref_after_the_index_was_written() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    let (main, later) = (repo.id("main"), repo.id("later"));
    std::fs::write(repo.git_dir.join("refs/heads/main.lock"), "").expect("write the lock");
    assert!(!git_reset(&repo.path, Mixed, &later).status.success());
    assert_eq!(repo.id("main"), main);
    assert_eq!(repo.git(&["diff", "--cached", "--name-only", "later"]), "");
}

/// git goes on without `ORIG_HEAD`.
#[test]
fn an_orig_head_that_cannot_be_written_stops_the_reset_before_anything_changes() {
    for (name, content) in [("ORIG_HEAD.lock", ""), ("ORIG_HEAD", "broken\n")] {
        for kind in [Mixed, Hard] {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let [theirs, ours] = ["git", "own"].map(|side| {
                let repo = Repo::init(&dir.path().join(side), Format::Sha1, false);
                base(&repo);
                merging(&repo);
                std::fs::write(repo.git_dir.join(name), content).expect("write");
                repo
            });
            let target = ours.id("later");
            assert!(git_reset(&theirs.path, kind, &target).status.success());
            assert_eq!(theirs.id("HEAD"), target);
            let before = State::take(&ours.path, Mixed);
            let result = own_reset(&ours.path, kind, &target, |prepare| prepare);
            assert!(matches!(result, Err(Error::Ref(_))), "{name}: {result:?}");
            assert_eq!(State::take(&ours.path, Mixed), before, "{name} {kind:?}");
        }
    }
}

#[test]
fn a_locked_orig_head_stops_every_kind_and_the_creation_of_a_branch() {
    for (is_unborn, kinds) in [(false, &[Soft][..]), (true, ALL)] {
        for kind in kinds {
            let dir = tempfile::tempdir().expect("create temporary directory");
            let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
            base(&repo);
            repo.git(&["update-ref", "ORIG_HEAD", "main"]);
            if is_unborn {
                unborn(&repo);
            }
            std::fs::write(repo.git_dir.join("ORIG_HEAD.lock"), "").expect("write the lock");
            let before = State::take(&repo.path, Mixed);
            let result = own_reset(&repo.path, *kind, &repo.id("later"), |prepare| prepare);
            assert!(matches!(result, Err(Error::Ref(_))), "{result:?}");
            assert_eq!(State::take(&repo.path, Mixed), before, "{kind:?}");
        }
    }
}

#[test]
fn packed_refs_are_moved() {
    let packed = |repo: &Repo| {
        repo.git(&["pack-refs", "--all"]);
        assert!(!repo.git_dir.join("refs/heads/main").exists());
    };
    for target in ["HEAD", "later"] {
        compare(packed, ALL, target, true);
    }
}

/// git writes the ref without looking at the lock.
#[test]
fn locked_packed_refs_stop_the_reset_before_anything_changes() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    let later = repo.id("later");
    repo.git(&["pack-refs", "--all"]);
    repo.git(&["config", "core.packedRefsTimeout", "0"]);
    std::fs::write(repo.git_dir.join("packed-refs.lock"), "").expect("write the lock");
    let before = State::take(&repo.path, Mixed);
    let result = own_reset(&repo.path, Hard, &later, |prepare| prepare);
    assert!(matches!(result, Err(Error::Ref(_))), "{result:?}");
    assert_eq!(State::take(&repo.path, Mixed), before);
    assert!(git_reset(&repo.path, Hard, &later).status.success());
    assert_eq!(repo.id("main"), later);
}

/// As git, which removes the state of the merge even if the refs are not written.
#[test]
fn a_reflog_that_cannot_be_written_leaves_no_merge() {
    for kind in [Mixed, Hard] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
        base(&repo);
        merging(&repo);
        let main = repo.id("main");
        let log = repo.git_dir.join("logs/refs/heads/main");
        let writable = std::fs::metadata(&log).expect("metadata").permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&log, read_only).expect("make it read-only");
        let result = own_reset(&repo.path, kind, &repo.id("later"), |prepare| prepare);
        std::fs::set_permissions(&log, writable).expect("make it writable");
        let checked_out = match result {
            Err(Error::NotUpdated { checkout, .. }) => checkout.is_some(),
            result => panic!("{result:?}"),
        };
        assert_eq!(checked_out, kind == Hard);
        assert_eq!(repo.id("main"), main);
        assert!(!repo.git_dir.join("MERGE_HEAD").exists());
    }
}

/// `HEAD` at a commit that is missing: git does not write its id to `ORIG_HEAD`.
#[test]
fn a_missing_commit_can_be_left() {
    let setup = |repo: &Repo| {
        let missing = "1".repeat(repo.id("HEAD").len());
        write(repo, ".git/refs/heads/main", &format!("{missing}\n"));
    };
    compare(setup, &[Soft, Mixed], "later", true);
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    let later = repo.id("later");
    setup(&repo);
    let index = std::fs::read(repo.git_dir.join("index")).expect("read the index");
    let result = own_reset(&repo.path, Hard, &later, |prepare| prepare);
    assert!(matches!(result, Err(Error::Checkout(_))), "{result:?}");
    assert_eq!(
        std::fs::read(repo.git_dir.join("index")).expect("read the index"),
        index
    );
}

/// gix opens such a repository if it has no format version at all. git does not.
#[test]
fn a_second_object_format_is_refused() {
    for kind in ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
        base(&repo);
        let (main, later) = (repo.id("main"), repo.id("later"));
        repo.git(&["config", "--unset", "core.repositoryFormatVersion"]);
        repo.git(&["config", "extensions.compatObjectFormat", "sha256"]);
        let result = own_reset(&repo.path, *kind, &later, |prepare| prepare);
        assert!(
            matches!(&result, Err(Error::Unsupported(what)) if what.contains("compatObjectFormat")),
            "{result:?}"
        );
        let value = std::fs::read_to_string(repo.git_dir.join("refs/heads/main")).expect("read");
        assert_eq!(value.trim_end(), main);
    }
}

#[test]
fn a_repository_of_another_user_is_refused() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
    base(&repo);
    let options = gix::open::Options::isolated().with_enforced_trust(gix::sec::Trust::Reduced);
    let opened = gix::open_opts(&repo.path, options).expect("open repository");
    for prepare in [
        reset::soft(&opened, Target::Head),
        reset::mixed(&opened, Target::Head),
        reset::hard(&opened, Target::Head),
    ] {
        let result = prepare.execute(&mut gix::progress::Discard, &AtomicBool::new(false));
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    }
}

#[test]
fn a_locked_index_stops_the_reset_before_anything_changes() {
    for kind in ALL {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let repo = Repo::init(&dir.path().join("repo"), Format::Sha1, false);
        base(&repo);
        dirty(&repo);
        std::fs::write(repo.git_dir.join("index.lock"), "").expect("write the lock");
        let before = State::take(&repo.path, Mixed);
        let result = own_reset(&repo.path, *kind, &repo.id("later"), |prepare| prepare);
        match kind {
            Soft => {
                result.expect("a soft reset does not write the index");
                continue;
            }
            Mixed => assert!(
                matches!(result, Err(Error::Index(index::Error::Locked))),
                "{result:?}"
            ),
            Hard => assert!(
                matches!(result, Err(Error::Checkout(checkout::Error::Locked))),
                "{result:?}"
            ),
        }
        assert_eq!(State::take(&repo.path, Mixed), before, "{kind:?}");
    }
}

#[test]
fn an_interruption_changes_nothing() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let path = dir.path().join("repo");
    let repo = Repo::init(&path, Format::Sha1, false);
    base(&repo);
    dirty(&repo);
    let before = State::take(&path, Mixed);
    let opened = open(&path);
    let later = gix::ObjectId::from_hex(repo.id("later").as_bytes()).expect("an id");
    for prepare in [reset::mixed(&opened, later), reset::hard(&opened, later)] {
        let result = prepare.execute(&mut gix::progress::Discard, &AtomicBool::new(true));
        let interrupted = matches!(
            result,
            Err(Error::Index(index::Error::Interrupted)
                | Error::Checkout(checkout::Error::Interrupted))
        );
        assert!(interrupted, "{result:?}");
        assert_eq!(State::take(&path, Mixed), before);
    }
}

// Filter drivers.

/// A process gets the branch only where the target is `HEAD`, and the commit always.
#[test]
fn a_hard_reset_runs_filters_as_git_does() {
    let program = git::shell_path(Path::new(env!("CARGO_BIN_EXE_gitperoxide-filter")));
    for (detached, target, has_ref) in [
        (false, "HEAD", true),
        (true, "HEAD", false),
        (false, "later", false),
    ] {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let runs = ["git", "own"].map(|name| {
            let repo = Repo::init(&dir.path().join(name).join("repo"), Format::Sha1, false);
            base(&repo);
            for branch in ["main", "later"] {
                let entries = [
                    (File, ".gitattributes", "f filter=x\n"),
                    (File, "f", branch),
                ];
                let tree = git::tree(&repo.path, &entries);
                let commit = git::commit_tree(&repo.path, &tree, &[], branch);
                repo.git(&["update-ref", &format!("refs/heads/{branch}"), &commit]);
            }
            repo.git(&["reset", "--quiet", "--hard"]);
            if detached {
                detach(&repo);
            }
            let log = dir.path().join(name).join("log");
            let driver = format!("'{program}' process --log '{}'", git::shell_path(&log));
            repo.git(&["config", "filter.x.process", &driver]);
            repo.git(&["config", "filter.x.required", "true"]);
            write(&repo, "f", "a change of another size");
            let target = named(&repo, target);
            if name == "git" {
                let out = git_reset(&repo.path, Hard, &target);
                assert!(out.status.success(), "{out:?}");
            } else {
                let refused = own_reset(&repo.path, Hard, &target, |prepare| prepare);
                assert!(
                    matches!(
                        refused,
                        Err(Error::Checkout(checkout::Error::Unsupported(_)))
                    ),
                    "{refused:?}"
                );
                own_reset(&repo.path, Hard, &target, |prepare| {
                    prepare.run_filters(true)
                })
                .expect("reset");
            }
            let smudged: Vec<String> = std::fs::read_to_string(&log)
                .expect("read the log")
                .lines()
                .filter(|line| line.contains("smudge") && line.contains("treeish="))
                .map(str::to_owned)
                .collect();
            let content = std::fs::read_to_string(repo.path.join("f")).expect("read");
            (smudged, content)
        });
        assert_eq!(runs[0], runs[1], "{detached} {target}");
        assert_eq!(runs[0].0.len(), 1, "{:?}", runs[0]);
        assert_eq!(runs[0].0[0].contains("ref=refs/heads/main"), has_ref);
    }
}
