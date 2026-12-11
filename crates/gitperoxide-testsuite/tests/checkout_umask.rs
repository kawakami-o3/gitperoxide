//! A checkout under a umask of 077, alone in its test binary: the umask is a setting of the
//! whole process, which the tests of other binaries run in parallel with.
//!
//! git creates executable files with the permissions `0777` and other files with `0666`, both
//! reduced by the umask; gitperoxide gives them the same.

#![cfg(unix)]

use gitperoxide_testsuite::driver::{CheckoutResult, Driver, GitCli, Gitperoxide, Mode};
use gitperoxide_testsuite::git::Format;
use gitperoxide_testsuite::local_changes;
use gitperoxide_testsuite::snapshot::{ItemKind, Snapshot};

#[test]
fn new_files_get_the_permissions_git_gives_them() {
    // SAFETY: `umask` only changes the file mode creation mask of the process.
    unsafe { libc::umask(0o077) };
    for format in Format::ALL {
        for mode in Mode::ALL {
            let drivers: [&dyn Driver; 2] = [&GitCli, &Gitperoxide];
            let [git, ours] = drivers.map(|driver| {
                let repo =
                    local_changes::scenario("new_executable_and_regular_files").build(format);
                let result = driver.checkout_tree(&repo.path, &repo.target_commit, mode);
                assert_eq!(
                    result,
                    CheckoutResult::Ok {
                        not_removed: Vec::new()
                    },
                    "{format:?} {mode:?} {}",
                    driver.name()
                );
                Snapshot::take(&repo.path)
            });
            assert_eq!(ours, git, "{format:?} {mode:?}");
            let mode_of = |path: &str| {
                ours.worktree
                    .iter()
                    .find(|item| item.path == path)
                    .map(|item| item.kind.clone())
            };
            assert!(
                matches!(mode_of("x"), Some(ItemKind::File { mode: 0o700, .. })),
                "{:?}",
                mode_of("x")
            );
            assert!(
                matches!(mode_of("y"), Some(ItemKind::File { mode: 0o600, .. })),
                "{:?}",
                mode_of("y")
            );
        }
    }
}
