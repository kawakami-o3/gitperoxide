//! The checkout scenarios with local changes, run with git and with git2.

use std::path::Path;
use std::sync::Once;

use git2::build::CheckoutBuilder;
use gitperoxide_testsuite::driver::{CheckoutResult, Driver, GitCli, Mode};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::local_changes;
use gitperoxide_testsuite::snapshot::{self, Item};

/// What is compared between git and git2: whether the checkout succeeded, `git ls-files -s`,
/// and the worktree.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    succeeded: bool,
    index: String,
    worktree: Vec<Item>,
}

fn observe(path: &Path, succeeded: bool) -> Observed {
    Observed {
        succeeded,
        index: git::run(path, &["--no-optional-locks", "ls-files", "-s"]),
        worktree: snapshot::worktree(path),
    }
}

/// Keep libgit2 from reading the configuration of the user and the system.
fn isolate_libgit2() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let empty = std::env::temp_dir().join("gitperoxide-libgit2-compare-no-config");
        std::fs::create_dir_all(&empty).expect("create an empty directory");
        for level in [
            git2::ConfigLevel::System,
            git2::ConfigLevel::XDG,
            git2::ConfigLevel::Global,
            git2::ConfigLevel::ProgramData,
        ] {
            // SAFETY: called once, before any other libgit2 call of this test binary.
            unsafe { git2::opts::set_search_path(level, &empty) }
                .expect("set libgit2's configuration search path");
        }
    });
}

fn checkout_with_git2(path: &Path, target: &str, mode: Mode) -> bool {
    isolate_libgit2();
    let repo = git2::Repository::open(path).expect("open repository");
    let commit = repo
        .find_commit(git2::Oid::from_str(target).expect("valid id"))
        .expect("target commit");
    let mut builder = CheckoutBuilder::new();
    match mode {
        Mode::Safe => builder.safe(),
        Mode::Force => builder.force(),
    };
    repo.checkout_tree(commit.as_object(), Some(&mut builder))
        .is_ok()
}

/// The scenarios and modes where git2 differs from git, as `<id> safe` or `<id> force`.
/// `DIFFERENCES.md` describes them.
const DIFFERENCES: &[&str] = &[
    "1d safe",
    "2b safe",
    "3h safe",
    "3j force",
    "3k safe",
    "3l safe",
    "3l force",
    "4a safe",
    "4d force",
    "4e safe",
    "4h safe",
    "4j force",
    "6b safe",
    "6s1 safe",
    "6s3 safe",
    "9b force",
    "9c force",
    "staged_file_target_dir safe",
    "staged_dir_target_file safe",
    "intent_to_add_empty_target safe",
    "intent_to_add_empty_target_head_file safe",
    "ignored_3l safe",
    "ignored_3l force",
    "assume_unchanged_touched safe",
    "assume_unchanged_touched force",
    "file_at_parent_target_removes force",
    "dir_at_file_target_removes safe",
    "dir_at_file_target_removes force",
];

/// Run the scenario `id` in `mode` with git and with git2, and describe how they differ, if
/// they do.
fn compare(scenario: &local_changes::Scenario, mode: Mode) -> Option<String> {
    let repo = scenario.build(Format::Sha1);
    let succeeded = matches!(
        GitCli.checkout_tree(&repo.path, &repo.target_commit, mode),
        CheckoutResult::Ok { .. }
    );
    let with_git = observe(&repo.path, succeeded);

    let repo = scenario.build(Format::Sha1);
    let succeeded = checkout_with_git2(&repo.path, &repo.target_commit, mode);
    let with_git2 = observe(&repo.path, succeeded);

    (with_git != with_git2).then(|| format!("  git:  {with_git:?}\n  git2: {with_git2:?}"))
}

#[test]
fn differences_from_git_are_the_recorded_ones() {
    let runs: Vec<(String, local_changes::Scenario, Mode)> = local_changes::all()
        .into_iter()
        .flat_map(|scenario| {
            [(Mode::Safe, "safe"), (Mode::Force, "force")]
                .map(|(mode, name)| (format!("{} {name}", scenario.id), scenario.clone(), mode))
        })
        .collect();
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let chunk_size = runs.len().div_ceil(threads);
    let mut results: Vec<(String, Option<String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = runs
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(id, scenario, mode)| (id.clone(), compare(scenario, *mode)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("comparison thread"))
            .collect()
    });
    results.retain(|(_, difference)| difference.is_some());
    let differences: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    let details: String = results
        .iter()
        .map(|(id, difference)| format!("{id}:\n{}\n", difference.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(differences, DIFFERENCES, "\n{details}");
}
