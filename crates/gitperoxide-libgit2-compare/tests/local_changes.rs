//! The checkout scenarios with local changes, run with git and with git2.

use std::path::Path;
use std::sync::Once;

use git2::build::CheckoutBuilder;
use gitperoxide_testsuite::driver::{CheckoutResult, Driver, GitCli, Mode};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::local_changes;
use gitperoxide_testsuite::snapshot::{self, Item};

/// What is compared between git and git2: whether the checkout succeeded, `git ls-files -s`,
/// and the worktree, where the `.git` of a nested repository counts by its kind only.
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

/// Where a recorded difference shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shows {
    /// On every platform.
    Everywhere,
    /// Where the filesystem distinguishes case: `git init` then sets `core.ignorecase` to false,
    /// and libgit2 checks out the scenario differently. The same differences show on macOS with
    /// `core.ignorecase` set to false.
    CaseSensitive,
    /// Not on Windows, where git checks out the scenario as git2 does. `DIFFERENCES.md` says
    /// why for each scenario.
    NotWindows,
    /// Only on Windows, where the native line endings are CRLF.
    Windows,
    /// Where the filesystem ignores case: with `core.ignorecase` false, git refuses the scenario
    /// as git2 does.
    CaseInsensitive,
    /// Depending on the order in which the filesystem lists a directory: git removes a
    /// directory's entries in that order and stops at the first one it cannot remove, and git2
    /// removes none of them. On ext4 the order follows a hash seeded per filesystem, so whether
    /// git removes some entries before it stops can change from one machine to the next. These
    /// runs are left out of the comparison; the testsuite checks that gitperoxide removes only
    /// what git removes, whatever the order.
    ListingOrder,
}

/// The scenarios and modes where git2 differs from git, as `<id> safe` or `<id> force`, in the
/// order of the scenarios. `DIFFERENCES.md` describes them.
const DIFFERENCES: &[(&str, Shows)] = &[
    ("1d safe", Shows::Everywhere),
    ("2b safe", Shows::Everywhere),
    ("3h safe", Shows::Everywhere),
    ("3j force", Shows::Everywhere),
    ("3k safe", Shows::Everywhere),
    ("3l safe", Shows::Everywhere),
    ("3l force", Shows::Everywhere),
    ("4a safe", Shows::Everywhere),
    ("4d force", Shows::Everywhere),
    ("4e safe", Shows::Everywhere),
    ("4h safe", Shows::Everywhere),
    ("4j force", Shows::Everywhere),
    ("6b safe", Shows::NotWindows),
    ("6s1 safe", Shows::Everywhere),
    ("6s3 safe", Shows::Everywhere),
    ("9b force", Shows::Everywhere),
    ("9c force", Shows::Everywhere),
    ("staged_file_target_dir safe", Shows::CaseInsensitive),
    ("staged_dir_target_file safe", Shows::Everywhere),
    ("intent_to_add_empty_target safe", Shows::Everywhere),
    (
        "intent_to_add_empty_target_head_file safe",
        Shows::Everywhere,
    ),
    ("ignored_3l safe", Shows::Everywhere),
    ("ignored_3l force", Shows::Everywhere),
    ("assume_unchanged_touched safe", Shows::Everywhere),
    ("assume_unchanged_touched force", Shows::Everywhere),
    ("order force", Shows::CaseSensitive),
    ("file_at_parent_target_removes force", Shows::Everywhere),
    ("dir_at_file_target_removes safe", Shows::Everywhere),
    ("dir_at_file_target_removes force", Shows::Everywhere),
    ("symlink_parent_target_same force", Shows::CaseSensitive),
    ("symlink_parent_target_changes force", Shows::CaseSensitive),
    (
        "staged_deletion_symlink_parent_target_same force",
        Shows::CaseSensitive,
    ),
    (
        "staged_deletion_symlink_parent_target_changes force",
        Shows::CaseSensitive,
    ),
    (
        "unmerged_symlink_parent_target_changes force",
        Shows::CaseSensitive,
    ),
    (
        "symlink_at_tracked_path_target_same force",
        Shows::CaseSensitive,
    ),
    (
        "symlink_at_tracked_path_target_changes force",
        Shows::CaseSensitive,
    ),
    ("symlink_at_new_parent force", Shows::CaseSensitive),
    (
        "symlink_at_new_parent_with_file_outside force",
        Shows::CaseSensitive,
    ),
    ("symlinks_off_target_changes safe", Shows::NotWindows),
    ("symlinks_off_link_removed safe", Shows::NotWindows),
    ("symlinks_off_converted safe", Shows::NotWindows),
    ("executable_bits_of_others safe", Shows::CaseSensitive),
    ("executable_bits_of_others force", Shows::CaseSensitive),
    ("executable_bits_of_others_racy safe", Shows::CaseSensitive),
    ("executable_bits_of_others_racy force", Shows::CaseSensitive),
    ("link_target_changes_in_worktree safe", Shows::Everywhere),
    ("untracked_link_at_new_file force", Shows::CaseSensitive),
    (
        "staged_deletion_link_target_removes force",
        Shows::Everywhere,
    ),
    (
        "staged_deletion_link_target_same force",
        Shows::CaseSensitive,
    ),
    (
        "staged_deletion_link_target_changes force",
        Shows::CaseSensitive,
    ),
    ("unmerged_link_target_changes force", Shows::CaseSensitive),
    ("df_file_to_dir_missing safe", Shows::Everywhere),
    ("df_file_to_dir_missing force", Shows::Everywhere),
    ("df_file_to_dir_already_dir safe", Shows::Everywhere),
    ("df_file_to_dir_already_dir force", Shows::Everywhere),
    ("df_dir_to_file_untracked safe", Shows::Everywhere),
    ("df_dir_to_file_untracked force", Shows::CaseSensitive),
    ("df_dir_to_file_untracked_nested safe", Shows::Everywhere),
    (
        "df_dir_to_file_untracked_nested force",
        Shows::CaseSensitive,
    ),
    ("df_dir_to_file_ignored safe", Shows::CaseSensitive),
    ("df_dir_to_file_ignored force", Shows::CaseSensitive),
    (
        "df_dir_to_file_ignored_directory safe",
        Shows::CaseSensitive,
    ),
    (
        "df_dir_to_file_ignored_directory force",
        Shows::CaseSensitive,
    ),
    (
        "df_dir_to_file_ignored_and_untracked safe",
        Shows::Everywhere,
    ),
    (
        "df_dir_to_file_ignored_and_untracked force",
        Shows::CaseSensitive,
    ),
    ("df_dir_to_file_empty_dir safe", Shows::CaseSensitive),
    ("df_dir_to_file_empty_dir force", Shows::CaseSensitive),
    ("df_dir_to_file_missing_dir safe", Shows::Everywhere),
    ("df_dir_to_file_missing_dir force", Shows::Everywhere),
    ("df_dir_to_file_file force", Shows::Everywhere),
    ("df_dir_to_file_nested_repo safe", Shows::Everywhere),
    ("df_dir_to_file_nested_repo force", Shows::CaseSensitive),
    ("df_staged_deletion_file_to_dir safe", Shows::Everywhere),
    ("df_staged_change_dir_to_file safe", Shows::Everywhere),
    ("df_staged_addition_dir_to_file safe", Shows::CaseSensitive),
    ("df_staged_deletion_dir_to_file safe", Shows::Everywhere),
    ("df_new_file_dir_ignored_deep safe", Shows::Everywhere),
    ("df_new_file_dir_empty safe", Shows::Everywhere),
    (
        "df_tracked_dir_target_removes_empty safe",
        Shows::Everywhere,
    ),
    (
        "df_tracked_dir_target_removes_empty force",
        Shows::NotWindows,
    ),
    (
        "df_tracked_dir_target_removes_ignored safe",
        Shows::Everywhere,
    ),
    (
        "df_tracked_dir_target_removes_ignored force",
        Shows::Everywhere,
    ),
    ("df_tracked_dir_below_new_file safe", Shows::CaseInsensitive),
    ("df_tracked_dir_below_new_file force", Shows::CaseSensitive),
    (
        "df_staged_deletion_dir_target_removes safe",
        Shows::Everywhere,
    ),
    (
        "df_staged_deletion_dir_target_removes force",
        Shows::Everywhere,
    ),
    (
        "df_staged_deletion_dir_untracked_target_removes safe",
        Shows::Everywhere,
    ),
    ("df_order_changed_and_untracked force", Shows::CaseSensitive),
    ("df_order_untracked_dot force", Shows::CaseSensitive),
    ("df_order_untracked_dash force", Shows::CaseSensitive),
    ("df_order_untracked_zero force", Shows::CaseSensitive),
    ("df_order_new_file_dir_dot force", Shows::CaseSensitive),
    ("df_dir_to_file_untracked_link safe", Shows::Everywhere),
    ("df_dir_to_file_untracked_link force", Shows::CaseSensitive),
    ("df_dir_to_file_link_outside force", Shows::Everywhere),
    ("df_new_file_dir_ignored_link safe", Shows::Everywhere),
    ("df_fail_one safe", Shows::Everywhere),
    ("df_fail_first_of_two safe", Shows::Everywhere),
    ("df_fail_second_of_two safe", Shows::Everywhere),
    ("df_fail_one force", Shows::ListingOrder),
    ("df_fail_first_of_two force", Shows::ListingOrder),
    ("df_fail_second_of_two force", Shows::ListingOrder),
    ("df_fail_ignored safe", Shows::Everywhere),
    ("df_fail_ignored force", Shows::Everywhere),
    ("fold_long_s_to_dir safe", Shows::CaseInsensitive),
    ("fold_dir_to_long_s safe", Shows::CaseInsensitive),
    ("fold_dir_to_long_s_untracked safe", Shows::CaseInsensitive),
    ("fold_new_long_s_over_dir safe", Shows::CaseInsensitive),
    ("fold_sharp_s_to_dir safe", Shows::CaseInsensitive),
    ("fold_dir_to_sharp_s_untracked safe", Shows::CaseInsensitive),
    ("fold_long_s_to_dir_case_off safe", Shows::CaseInsensitive),
    ("fold_dir_to_long_s_case_off safe", Shows::CaseInsensitive),
    (
        "fold_dir_to_long_s_untracked_case_off safe",
        Shows::CaseInsensitive,
    ),
    (
        "fold_dir_to_long_s_untracked_case_off force",
        Shows::CaseInsensitive,
    ),
    (
        "fold_new_long_s_over_dir_case_off force",
        Shows::CaseInsensitive,
    ),
    ("fold_sharp_s_to_dir_case_off safe", Shows::CaseInsensitive),
    (
        "fold_dir_to_sharp_s_untracked_case_off safe",
        Shows::CaseInsensitive,
    ),
    (
        "fold_dir_to_sharp_s_untracked_case_off force",
        Shows::CaseInsensitive,
    ),
    ("add_plaindir safe", Shows::Everywhere),
    ("add_plaindir force", Shows::Everywhere),
    ("add_clone_same safe", Shows::Everywhere),
    ("add_clone_same force", Shows::Everywhere),
    ("add_clone_other safe", Shows::Everywhere),
    ("add_clone_other force", Shows::Everywhere),
    ("add_file force", Shows::CaseSensitive),
    ("add_ignored safe", Shows::CaseSensitive),
    ("add_ignored force", Shows::CaseSensitive),
    ("add_other_case safe", Shows::CaseInsensitive),
    ("add_other_case force", Shows::CaseInsensitive),
    ("add_emptydir_nested safe", Shows::Everywhere),
    ("add_emptydir_nested force", Shows::Everywhere),
    ("add_plaindir_deep safe", Shows::Everywhere),
    ("add_plaindir_deep force", Shows::Everywhere),
    ("add_clone_same_untr safe", Shows::Everywhere),
    ("add_clone_same_untr force", Shows::Everywhere),
    ("add_gitfile safe", Shows::Everywhere),
    ("add_gitfile force", Shows::Everywhere),
    ("add_gitfile_untr safe", Shows::Everywhere),
    ("add_gitfile_untr force", Shows::Everywhere),
    ("add_bare_git safe", Shows::Everywhere),
    ("add_bare_git force", Shows::Everywhere),
    ("rec_add_plain force", Shows::Everywhere),
    ("rec_add_clone safe", Shows::Everywhere),
    ("rec_add_clone force", Shows::Everywhere),
    ("chg_absent safe", Shows::Everywhere),
    ("chg_file safe", Shows::Everywhere),
    ("chg_file force", Shows::CaseSensitive),
    ("au_chg_file safe", Shows::Everywhere),
    ("au_chg_file force", Shows::CaseSensitive),
    ("rm_clone safe", Shows::Everywhere),
    ("rm_clone force", Shows::Everywhere),
    ("rm_clone_other safe", Shows::Everywhere),
    ("rm_clone_other force", Shows::Everywhere),
    ("rm_gitfile safe", Shows::Everywhere),
    ("rm_gitfile force", Shows::Everywhere),
    ("rm_clone_nested safe", Shows::Everywhere),
    ("rm_clone_nested force", Shows::Everywhere),
    ("rm_plaindir safe", Shows::Everywhere),
    ("rm_plaindir force", Shows::Everywhere),
    ("rm_file safe", Shows::Everywhere),
    ("rm_file force", Shows::Everywhere),
    ("same_file force", Shows::CaseSensitive),
    ("st_I_other safe", Shows::Everywhere),
    ("st_add_clone force", Shows::Everywhere),
    ("st_add_M_same safe", Shows::Everywhere),
    ("st_rmcached_Mrm_empty safe", Shows::Everywhere),
    ("st_rmcached_Mrm_empty force", Shows::Everywhere),
    ("st_rmcached_Msame force", Shows::Everywhere),
    ("st_rmcached_Mchg safe", Shows::Everywhere),
    ("st_rmcached_Mchg force", Shows::Everywhere),
    ("st_rmcached_file force", Shows::Everywhere),
    ("st_rmcached_file_Msame force", Shows::CaseSensitive),
    ("st_rmcached_plain_Msame force", Shows::Everywhere),
    ("st_rmcached_plain_Mchg safe", Shows::Everywhere),
    ("st_rmcached_plain_Mchg force", Shows::Everywhere),
    ("st_g_to_dir_Mback force", Shows::Everywhere),
    ("st_rmcached_case_Msame force", Shows::CaseInsensitive),
    ("st_rmcached_case_Mchg safe", Shows::Everywhere),
    ("st_rmcached_case_Mchg force", Shows::Everywhere),
    ("t_file2g_case safe", Shows::CaseInsensitive),
    ("t_file2g_case force", Shows::CaseInsensitive),
    ("t_file2g_dirat safe", Shows::Everywhere),
    ("t_file2g_dirat force", Shows::Everywhere),
    ("t_file2g_dirat_plain safe", Shows::Everywhere),
    ("t_file2g_dirat_plain force", Shows::Everywhere),
    ("t_g2file_absent safe", Shows::Everywhere),
    ("t_g2file_absent force", Shows::Everywhere),
    ("t_dir2g_nested safe", Shows::Everywhere),
    ("t_dir2g_nested force", Shows::Everywhere),
    ("t_g2dir_absent safe", Shows::Everywhere),
    ("t_g2dir_absent force", Shows::Everywhere),
    ("t_g2dir_clone safe", Shows::Everywhere),
    ("t_g2dir_clone force", Shows::Everywhere),
    ("t_g2dir_clone_collide safe", Shows::Everywhere),
    ("t_g2dir_clone_collide force", Shows::Everywhere),
    ("st_g_M_dir safe", Shows::Everywhere),
    ("st_g_M_dir_empty safe", Shows::Everywhere),
    ("st_dir_M_g safe", Shows::Everywhere),
    ("st_del_new_g safe", Shows::Everywhere),
    ("st_del_new_g force", Shows::Everywhere),
    ("rec_chg safe", Shows::Everywhere),
    ("rec_chg force", Shows::Everywhere),
    ("add_symlink force", Shows::CaseSensitive),
    ("chg_symlink safe", Shows::Everywhere),
    ("chg_symlink force", Shows::CaseSensitive),
    ("rm_symlink safe", Shows::Everywhere),
    ("rm_symlink force", Shows::Everywhere),
    ("g_to_file_link safe", Shows::Everywhere),
    ("g_rm_link_dir_parent safe", Shows::Everywhere),
    ("co6_add_attributes safe", Shows::Everywhere),
    ("co6_add_attributes force", Shows::Everywhere),
    ("co6_change_attributes safe", Shows::Everywhere),
    ("co6_change_attributes force", Shows::Everywhere),
    ("co6_worktree_attributes safe", Shows::Everywhere),
    ("co6_nested_attributes safe", Shows::Everywhere),
    ("co6_nested_attributes force", Shows::Everywhere),
    (
        "co6_attributes_change_unchanged_file safe",
        Shows::Everywhere,
    ),
    (
        "co6_attributes_change_unchanged_file force",
        Shows::Everywhere,
    ),
    ("co6_eol_crlf safe", Shows::Everywhere),
    ("co6_eol_crlf force", Shows::Everywhere),
    ("co6_text_native safe", Shows::Windows),
    ("co6_text_native force", Shows::Windows),
    ("co6_text_auto_crlf_blob safe", Shows::Everywhere),
    ("co6_text_auto_crlf_blob force", Shows::Everywhere),
    ("co6_text_auto_lf_blob safe", Shows::Everywhere),
    ("co6_text_auto_lf_blob force", Shows::Everywhere),
    ("co6_text_auto_nul_blob safe", Shows::Everywhere),
    ("co6_text_auto_nul_blob force", Shows::Everywhere),
    ("co6_crlf_attribute safe", Shows::Everywhere),
    ("co6_crlf_attribute force", Shows::Everywhere),
    ("co6_crlf_unset safe", Shows::Everywhere),
    ("co6_crlf_unset force", Shows::Everywhere),
    ("co6_text_unset safe", Shows::Everywhere),
    ("co6_text_unset force", Shows::Everywhere),
    ("co6_text_crlf_blob safe", Shows::Everywhere),
    ("co6_text_crlf_blob force", Shows::Everywhere),
    ("co6_ident_crlf safe", Shows::Everywhere),
    ("co6_ident_crlf force", Shows::Everywhere),
    ("co6_long_line_2047 safe", Shows::Everywhere),
    ("co6_long_line_2047 force", Shows::Everywhere),
    ("co6_written_as_lf safe", Shows::Everywhere),
    ("co6_written_as_lf_unchanged force", Shows::Everywhere),
    ("co6_ident_rewritten safe", Shows::Everywhere),
    ("co6_ident_rewritten_kept force", Shows::Everywhere),
    ("co6_touched_crlf safe", Shows::Everywhere),
    ("co6_touched_conversion_changes safe", Shows::Everywhere),
    ("co6_touched_conversion_changes force", Shows::Everywhere),
    ("co6_encoding safe", Shows::Everywhere),
    ("co6_encoding force", Shows::Everywhere),
    ("co6_encoding_without_value safe", Shows::Everywhere),
    ("co6_encoding_without_value force", Shows::Everywhere),
    ("co6_ident_expanded_space safe", Shows::Everywhere),
    ("co6_ident_expanded_space force", Shows::Everywhere),
    ("co6_eol_bogus safe", Shows::Everywhere),
    ("co6_eol_bogus force", Shows::Everywhere),
    ("co6_eol_without_value safe", Shows::Everywhere),
    ("co6_eol_without_value force", Shows::Everywhere),
    ("co6_long_line_2048 safe", Shows::Everywhere),
    ("co6_long_line_2048 force", Shows::Everywhere),
    ("co6_long_line_2048_crlf safe", Shows::Everywhere),
    ("co6_long_line_2048_crlf force", Shows::Everywhere),
    ("co6_attributes_bom safe", Shows::Everywhere),
    ("co6_attributes_bom force", Shows::Everywhere),
    ("co6_index_attributes_bom safe", Shows::Everywhere),
    ("co6_index_attributes_bom force", Shows::Everywhere),
    ("co6_attr_tree safe", Shows::Everywhere),
    ("co6_attr_tree force", Shows::Everywhere),
    ("co6_attributes_file_macro_use safe", Shows::Everywhere),
    ("co6_attributes_file_macro_use force", Shows::Everywhere),
    ("co6_attributes_file_nul safe", Shows::Everywhere),
    ("co6_attributes_file_nul force", Shows::Everywhere),
    ("co6_attributes_file_long_line safe", Shows::Everywhere),
    ("co6_attributes_file_long_line force", Shows::Everywhere),
    ("co6_attributes_file_quoted_macro safe", Shows::Everywhere),
    ("co6_attributes_file_quoted_macro force", Shows::Everywhere),
    ("co6_attributes_file_macro_again safe", Shows::Everywhere),
    ("co6_attributes_file_macro_again force", Shows::Everywhere),
    ("co6_attributes_file_modified safe", Shows::Everywhere),
    ("co6_attributes_file_encoding safe", Shows::Everywhere),
    ("co6_attributes_file_encoding force", Shows::Everywhere),
    ("co6_attributes_file_touched force", Shows::Everywhere),
];

/// The recorded differences that show on this platform.
///
/// Scenarios that need what a platform lacks (symbolic links, executable bits) are only defined
/// where they can run, so differences of scenarios that `local_changes::all()` does not have
/// here are left out: the scenario list already says where each scenario runs, which a
/// platform condition here would repeat.
fn expected_differences() -> Vec<&'static str> {
    let case_sensitive = filesystem_distinguishes_case();
    let scenarios: Vec<&str> = local_changes::all()
        .iter()
        .map(|scenario| scenario.id)
        .collect();
    // Every scenario is defined on Unix, so there a recorded difference whose scenario is
    // missing is a misspelt or outdated record, not one of another platform.
    #[cfg(unix)]
    for (run, _) in DIFFERENCES {
        let (id, _mode) = run.rsplit_once(' ').expect("an id and a mode");
        assert!(
            scenarios.contains(&id),
            "the recorded difference '{run}' names no scenario"
        );
    }
    DIFFERENCES
        .iter()
        .filter(|(run, _)| {
            let (id, _mode) = run.rsplit_once(' ').expect("an id and a mode");
            scenarios.contains(&id)
        })
        .filter(|(_, shows)| match shows {
            Shows::Everywhere => true,
            Shows::CaseSensitive => case_sensitive,
            Shows::CaseInsensitive => !case_sensitive,
            Shows::NotWindows => !cfg!(windows),
            Shows::Windows => cfg!(windows),
            Shows::ListingOrder => false,
        })
        .map(|(id, _)| *id)
        .collect()
}

/// Whether the filesystem of the temporary directory, where the scenarios run, distinguishes
/// case.
fn filesystem_distinguishes_case() -> bool {
    let dir = std::env::temp_dir().join(format!("gitperoxide-case-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create probe directory");
    std::fs::write(dir.join("a"), "").expect("write probe");
    let distinguishes = !dir.join("A").exists();
    std::fs::remove_dir_all(&dir).expect("remove probe directory");
    distinguishes
}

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
    results.retain(|(id, difference)| {
        difference.is_some()
            && !DIFFERENCES
                .iter()
                .any(|(run, shows)| *run == id.as_str() && *shows == Shows::ListingOrder)
    });
    let differences: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    let details: String = results
        .iter()
        .map(|(id, difference)| format!("{id}:\n{}\n", difference.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(differences, expected_differences(), "\n{details}");
}
