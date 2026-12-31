# Differences between libgit2 and git in checkouts with local changes

gitperoxide's `checkout::tree` follows git: `Mode::Safe` behaves as `git read-tree -m -u <HEAD> <tree>`
and `Mode::Force` as `git read-tree --reset -u <tree>`. Programs moving from git2 may rely on
`CheckoutBuilder::safe()` and `CheckoutBuilder::force()` instead. This file lists where those two
differ from git, so that such programs know where gitperoxide behaves differently from what they
had.

The list comes from the test in `tests/local_changes.rs`, which runs every checkout scenario with
local changes of `gitperoxide-testsuite` (`src/local_changes.rs`) in a SHA-1 repository, once with
git 2.98 and once with git2 0.20.4 (libgit2 1.9.7, `Repository::checkout_tree` with the target
commit, which writes the index and leaves `HEAD` alone). It compares whether the checkout
succeeded, `git ls-files -s` afterwards, and the files in the worktree, where the `.git` of a
nested repository (a submodule's) is compared by whether it is a file or a directory only. The
test fails if the scenarios that differ are not exactly the ones below. Everything here was
observed in those runs; nothing is taken from libgit2's documentation.

The test runs on Linux, macOS and Windows. The tables under "Safe" and "Force" hold on all three,
except as "Differences that depend on the platform" says.

Scenario ids are the rows of the table the checkout is designed from (`1a` to `12a`) or the names
in `local_changes.rs`. In every repository, `HEAD` has the file `keep`, which no scenario changes.
"Target" is the tree checked out.

## Safe

| Scenario | Local state | git (and gitperoxide) | git2 `safe()` |
|---|---|---|---|
| `1d` | The worktree file was changed to the target's content. | Refuses: the file is not up to date. | Succeeds: the index takes the target's entry. |
| `2b` | The file was deleted from the worktree; the target changes it. | Succeeds and writes the target's file. | Fails; nothing changes. |
| `3h` | Staged addition of a file the target has with the same content. | Succeeds and keeps the entry. | Fails; nothing changes. |
| `4a`, `4h` | Staged change (`4a`) or addition (`4h`) equal to the target, with a further change in the worktree. | Succeeds and keeps the entry and the file. | Fails; nothing changes. |
| `4e` | Staged change equal to the target, with the file deleted from the worktree. | Succeeds and keeps the entry; the file stays deleted. | Fails; nothing changes. |
| `3k` | Staged deletion, the file left in the worktree with `HEAD`'s content; the target changes it. | Refuses: the entry would be overwritten. | Succeeds: the index and the file take the target's version. |
| `3l` | Staged deletion, the file left in the worktree; the target removes it. | Refuses: the untracked file would be removed. | Succeeds and removes the file. |
| `ignored_3l` | As `3l`, with the file ignored. | Succeeds and leaves the file. gitperoxide refuses, as for `3l`. | Succeeds and removes the file. |
| `6b` | A same-size edit with the modification time restored; only the status change time shows it (`core.trustCTime` is true). | Refuses: the file is not up to date. | Succeeds and overwrites the edit with the target's file. |
| `6s1`, `6s3` | A file that was only touched (newer modification time, same content); the target changes (`6s1`) or removes (`6s3`) it. | git refuses: the file is not up to date. gitperoxide compares the content and succeeds, as git2 does. | Succeeds and writes or removes the file. |
| `assume_unchanged_touched` | As `6s1`, for an entry marked assume-unchanged. | git refuses. gitperoxide succeeds, as git2 does. | Succeeds and writes the target's file. |
| `staged_file_target_dir` | Staged addition of the file `s`; the target adds `s/x`. | Succeeds: the staged entry is dropped and `s/x` is written. gitperoxide refuses: the staged entry would be overwritten. | Fails; nothing changes. |
| `staged_dir_target_file` | Staged addition of `s/x`; the target adds the file `s`. | Succeeds: the staged entry is dropped and `s` is written. gitperoxide refuses: the staged entry would be overwritten. | Fails; nothing changes. |
| `intent_to_add_empty_target`, `intent_to_add_empty_target_head_file` | An intent-to-add entry where the target has an empty file. | Succeeds and keeps the intent-to-add entry. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `dir_at_file_target_removes` | A tracked file replaced by a directory with a file in it; the target removes the path. | Refuses: the untracked files in the directory would be lost. | Succeeds, but leaves the index entry of the removed path. |
| `symlinks_off_target_changes`, `symlinks_off_link_removed` | With `core.symlinks=false`, a symbolic link that git wrote as a regular file with the link's target; the target changes (`symlinks_off_target_changes`) or removes (`symlinks_off_link_removed`) the link. | Succeeds: the file is unchanged, so it is replaced or removed. | Fails; nothing changes. |
| `symlinks_off_converted` | As `symlinks_off_target_changes`, with an `ident` attribute for the link's path. | Succeeds. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `link_target_changes_in_worktree` | A symbolic link pointed to the target's link target in the worktree; the target changes the link. | Refuses: the link is not up to date. | Succeeds: the index takes the target's entry. |
| `df_file_to_dir_missing` (also with `force()`) | A tracked file `a` deleted from the worktree; the target replaces it by `a/x`. | Succeeds and writes `a/x`. | Fails; nothing changes. |
| `df_file_to_dir_already_dir` | A tracked file `a` replaced by a directory with an untracked file; the target replaces `a` by `a/x`. | Refuses: the untracked files would be lost. gitperoxide refuses it as unsupported. | Succeeds: the untracked file is removed and `a/x` is written. |
| `df_dir_to_file_untracked`, `df_dir_to_file_untracked_nested`, `df_dir_to_file_ignored_and_untracked`, `df_dir_to_file_nested_repo`, `df_dir_to_file_untracked_link` | The directory `d` of a tracked `d/x` holds an untracked file, a file in a subdirectory, ignored and untracked files, a repository or a symbolic link; the target replaces `d` by a file. | Refuses: the untracked files in `d` would be lost. | Succeeds: the directory is removed with its content and `d` is written. |
| `df_dir_to_file_missing_dir` (also with `force()`) | The directory of a tracked `d/x` deleted from the worktree; the target replaces it by the file `d`. | Succeeds and writes `d`. | Succeeds, but the index has no entry `d` and the worktree no file `d`. |
| `df_staged_deletion_file_to_dir` | Staged deletion of `a`, the file left in the worktree; the target adds `a/x`. | Refuses: the untracked file would be removed. | Succeeds: the file is replaced by `a/x`. |
| `df_staged_change_dir_to_file` | Staged change of `d/x`; the target replaces `d` by a file. | Succeeds: the staged change is dropped and `d` is written. gitperoxide refuses: the staged entry would be overwritten. | Fails; nothing changes. |
| `df_staged_deletion_dir_to_file` | Staged deletion of `d/x`, the file left in the worktree; the target replaces `d` by a file. | Refuses: the untracked files in `d` would be lost. | Succeeds: the directory is replaced by the file. |
| `df_new_file_dir_ignored_deep`, `df_new_file_dir_ignored_link`, `df_new_file_dir_empty` | An untracked directory where the target adds a file, holding an ignored file in a subdirectory, an ignored symbolic link, or empty directories only. | Succeeds: the directory is replaced by the file. gitperoxide refuses the ignored file and link as untracked files that would be lost. | Fails; nothing changes. |
| `df_tracked_dir_target_removes_empty` | A tracked file `g` replaced by an empty directory; the target removes `g`. | Refuses: `g` is not up to date. | Succeeds: the entry and the directory are removed. |
| `df_tracked_dir_target_removes_ignored` | As `df_tracked_dir_target_removes_empty`, with an ignored file in the directory. | Refuses: `g` is not up to date. gitperoxide refuses: the untracked files in `g` would be lost. | Succeeds, but leaves the index entry of `g`. |
| `df_staged_deletion_dir_target_removes` (also with `force()`) | Staged deletion of `s`, an empty directory at `s`; the target removes `s`. | Succeeds and leaves the directory. | Succeeds and removes the directory. |
| `df_staged_deletion_dir_untracked_target_removes` | As `df_staged_deletion_dir_target_removes`, with an untracked file in the directory. | Refuses: the untracked files in `s` would be lost. | Succeeds and leaves the directory. |
| `df_fail_one`, `df_fail_first_of_two`, `df_fail_second_of_two` | A directory in the way of a file of the target holds untracked files and a directory that cannot be written. | Refuses: the untracked files would be lost. | Fails after removing tracked files and writing others; the index is unchanged. |
| `df_fail_ignored` (also with `force()`) | An untracked directory where the target adds a file holds an ignored file in a directory that cannot be written. | Fails at that directory, after writing the files before it; the index is unchanged. gitperoxide refuses: the untracked files would be lost. With `force()`, gitperoxide fails there before writing any file. | Fails; the worktree and the index are unchanged. |

## Force

| Scenario | Local state | git (and gitperoxide) | git2 `force()` |
|---|---|---|---|
| `3j` | Staged deletion, the file left in the worktree with `HEAD`'s content; the target has the file as `HEAD` has it. | The index has the target's entry again. | The index stays without the entry; the file stays. |
| `3l` | Staged deletion, the file left in the worktree; the target removes it. | The file stays, untracked. | The file is removed. |
| `ignored_3l` | As `3l`, with the file ignored. | The file stays. | The file is removed. |
| `4d` | Staged change, the worktree file back to `HEAD`'s content; the target has `HEAD`'s version. | The index takes the target's entry. | The index keeps the staged entry. |
| `4j` | Staged addition, the file deleted from the worktree; the target does not have the path. | The entry is removed from the index. | The index keeps the entry. |
| `9b`, `9c` | An entry marked assume-unchanged whose file was changed; the target changes (`9b`) or removes (`9c`) it. | Refuses: the file is not up to date. | Succeeds: the change is overwritten or the file removed. |
| `assume_unchanged_touched` | As `9b`, with the file only touched. | git refuses. gitperoxide succeeds, as git2 does. | Succeeds and writes the target's file. |
| `file_at_parent_target_removes` | The directory of a tracked file replaced by an untracked file; the target removes the tracked file. | git succeeds and leaves the untracked file. gitperoxide refuses it as unsupported. | Succeeds and removes the untracked file. |
| `dir_at_file_target_removes` | A tracked file replaced by a directory with a file in it; the target removes the path. | Succeeds, removes the entry and leaves the directory. | Succeeds, but leaves the index entry of the removed path. |
| `df_file_to_dir_already_dir` | A tracked file `a` replaced by a directory with an untracked file; the target replaces `a` by `a/x`. | git succeeds, leaves the untracked file and writes `a/x`. gitperoxide refuses it as unsupported. | Succeeds: the untracked file is removed and `a/x` is written. |
| `df_dir_to_file_file`, `df_dir_to_file_link_outside` | The directory of a tracked `d/x` replaced by a file or by a symbolic link out of the worktree; the target replaces `d` by a file. | git succeeds and replaces the file or link by the target's file. gitperoxide refuses it as unsupported. | Succeeds, but removes the file or link and does not write `d`, nor add it to the index. |
| `df_tracked_dir_target_removes_empty` | A tracked file `g` replaced by an empty directory; the target removes `g`. | Succeeds: the entry is removed and the directory stays. | Succeeds: the entry and the directory are removed. |
| `df_tracked_dir_target_removes_ignored` | As `df_tracked_dir_target_removes_empty`, with an ignored file in the directory. | Succeeds: the entry is removed and the directory stays. | Succeeds, but leaves the index entry of `g`. |
| `staged_deletion_link_target_removes` | Staged deletion, a symbolic link out of the worktree left at the path; the target removes it. | The link stays, untracked. | The link is removed. |

## Submodules

The scenarios with submodules (gitlinks, `160000`) come from
`tasks/2026-12-06-design/checkout5-investigation.md`. `sub` is the submodule's path; a "clone" is
a checked-out submodule with its own `.git` directory, a "gitfile clone" one whose `.git` is a
file pointing into `.git/modules`. git (and gitperoxide) change the gitlink's index entry only:
nothing in a submodule's directory is read, written or removed, the directory is created where
it is missing and removed where it is empty. gitperoxide refuses where git writes into a
submodule or removes it with its content, where a new gitlink's path has a directory with
anything in it (git updates the submodule there with `submodule.recurse` set in a configuration
that gitperoxide may not see), and where the rows say so.

| Scenario | Mode | Local state | git (and gitperoxide) | git2 |
|---|---|---|---|---|
| `add_plaindir`, `add_plaindir_deep`, `add_clone_same`, `add_clone_same_untr`, `add_clone_other`, `add_gitfile`, `add_gitfile_untr`, `add_bare_git` | `safe()` | The target adds the gitlink `sub`; the worktree has a directory there with an untracked file (`add_plaindir_deep`: in a subdirectory), a clone or gitfile clone (at the gitlink's commit or another, with changes or an untracked file), or an empty `.git` directory. | git succeeds: the index has the gitlink, the directory is left as it is. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `add_plaindir`, `add_plaindir_deep`, `add_clone_same`, `add_clone_same_untr`, `add_clone_other`, `add_gitfile`, `add_gitfile_untr`, `add_bare_git` | `force()` | As above. | As above. | Succeeds, but removes the content of the directory, the clone's repository included. |
| `add_emptydir_nested` | `safe()` | The target adds the gitlink `sub`; the worktree has a directory there with empty directories only. | Succeeds: the index has the gitlink, the directories are left as they are. | Fails; nothing changes. |
| `add_emptydir_nested` | `force()` | As above. | As above. | Succeeds and removes the empty directories in `sub`. |
| `rec_add_plain` | `force()` | With `submodule.recurse` and `.gitmodules`, the target adds the gitlink `sub`; the worktree has a directory there with an untracked file. | git fails: the submodule cannot check out its commit; nothing changes. gitperoxide refuses it as unsupported. | Succeeds: the index has the gitlink, the untracked file is removed. |
| `rec_add_clone` | `safe()` | With `submodule.recurse` and `.gitmodules`, the target adds the gitlink `sub`; the worktree has a clone at its commit. | git succeeds and moves the clone's repository into `.git/modules`. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `rec_add_clone` | `force()` | As above. | As above. | Succeeds, but removes the clone's repository and files. |
| `chg_absent` | `safe()` | The target changes the gitlink; its directory is missing. | Succeeds and creates the empty directory. | Fails; nothing changes. |
| `chg_file`, `au_chg_file` | `safe()` | The target changes the gitlink; a file is at its path (in `au_chg_file`, the entry is marked assume-unchanged). | git succeeds: the file is replaced by an empty directory. gitperoxide refuses: the path is not up to date. | Fails; nothing changes. |
| `rm_clone`, `rm_clone_other`, `rm_gitfile`, `rm_clone_nested`, `rm_plaindir` | both | The target removes the gitlink; its directory holds a clone (`rm_clone_other`: with changes; `rm_gitfile`: a gitfile clone; `rm_clone_nested`: at `p/sub`) or an untracked file. | Succeeds: the entry is removed, the directory stays ("unable to rmdir"). | Succeeds and removes the directory with its content, the clone's repository or `.git` file included. With `safe()`, `rm_clone_other` fails instead; nothing changes. |
| `rm_file` | `safe()` | The target removes the gitlink; a file is at its path. | git succeeds and leaves the file. gitperoxide refuses: the path is not up to date. | Fails; nothing changes. |
| `rm_file` | `force()` | As above. | The entry is removed, the file stays. | The file is removed. |
| `st_I_other` | `safe()` | A staged change of the gitlink to a commit the target does not have. | Refuses: the entry would be overwritten. | Succeeds: the index takes the target's gitlink. |
| `st_add_clone` | `force()` | A staged addition of a gitlink with a clone; the target does not have it. | The entry is removed, the clone stays. | The clone is removed. |
| `st_add_M_same` | `safe()` | A staged addition of the target's gitlink, with a clone at another commit. | Succeeds and keeps the entry. | Fails; nothing changes. |
| `st_rmcached_Mrm_empty` | both | A staged deletion of a gitlink whose empty directory is left; the target removes it. | Succeeds and leaves the directory. | Succeeds and removes the directory. |
| `st_rmcached_Msame` | `force()` | A staged deletion of a gitlink with a clone; the target has `HEAD`'s gitlink. | git: the index has the gitlink again; the clone stays. gitperoxide refuses it as unsupported, as writing the gitlink hides what is in its directory, which is shown as untracked while the deletion is staged. | The index has the gitlink again, but the clone's repository and files are removed. |
| `st_rmcached_Mchg` | `safe()` | A staged deletion of a gitlink with a clone; the target changes the gitlink. | Refuses: the entry would be overwritten. | Succeeds. |
| `st_rmcached_Mchg` | `force()` | As above. | git: the index has the target's gitlink. gitperoxide refuses it as unsupported, as writing the gitlink hides what is in its directory, which is shown as untracked while the deletion is staged. | The index has no entry for the path. |
| `st_rmcached_plain_Msame` | `force()` | A staged deletion of a gitlink whose directory holds an untracked file and no repository; the target has `HEAD`'s gitlink. | git: the index has the gitlink again; the file stays in its directory. gitperoxide refuses it as unsupported, as writing the gitlink hides what is in its directory, which is shown as untracked while the deletion is staged. | The file is removed. |
| `st_rmcached_plain_Mchg` | `safe()` | As above, the target changing the gitlink. | Refuses: the entry would be overwritten. | Succeeds; the index has no entry for the path. |
| `st_rmcached_plain_Mchg` | `force()` | As above. | git: the index has the target's gitlink; the file stays. gitperoxide refuses it as unsupported, as writing the gitlink hides what is in its directory, which is shown as untracked while the deletion is staged. | The index has no entry for the path. |
| `st_g_to_dir_Mback` | `force()` | The index replaces `HEAD`'s gitlink by `sub/x`, with an untracked file beside it; the target has the gitlink again. | git: the index has the gitlink; `sub/x` is removed and the untracked file stays. gitperoxide refuses it as unsupported, as writing the gitlink hides the untracked file. | The untracked file is removed too. |
| `st_rmcached_case_Mchg` | `safe()` | A staged deletion of a gitlink; the worktree has `SUB` with an untracked file (and no `sub`), with `core.ignoreCase` true; the target changes the gitlink. | Refuses: the entry would be overwritten. | Succeeds. |
| `st_rmcached_case_Mchg` | `force()` | As above. | The index has the target's gitlink. Where the filesystem ignores case, gitperoxide refuses it as unsupported, as git takes `SUB` for the gitlink's directory and no longer shows its file as untracked. | The index has no entry for the path. |
| `st_rmcached_file` | `force()` | A staged deletion of a gitlink, a file at its path; the target removes it. | The file stays. | The file is removed. |
| `t_file2g_dirat`, `t_file2g_dirat_plain` | `safe()` | A tracked file replaced by a clone, or by a directory with an untracked file; the target makes the path a gitlink. | Refuses: the file is not up to date. | Succeeds, removing what is in the directory. |
| `t_file2g_dirat`, `t_file2g_dirat_plain` | `force()` | As above. | git: the index has the gitlink, the directory is left as it is. gitperoxide refuses it as unsupported. | The index has the gitlink, what is in the directory is removed. |
| `t_g2file_absent` | both | The directory of a gitlink is missing; the target replaces the gitlink by a file. | Succeeds and writes the file. | Succeeds, but the index keeps the gitlink and the file is not written. |
| `t_dir2g_nested` | both | The directory of a tracked `sub/x` holds a repository of its own; the target replaces `sub` by a gitlink. | git succeeds: `sub/x` is removed, the index has the gitlink, the repository stays. gitperoxide refuses it as unsupported. | Fails; the index keeps `sub/x`. |
| `t_g2dir_absent` | both | The directory of a gitlink is missing; the target replaces the gitlink by `sub/x`. | Succeeds and writes `sub/x`. | Fails; nothing changes. |
| `t_g2dir_clone` | both | A clone at a gitlink that the target replaces by `sub/x`. | git succeeds and writes `sub/x` into the clone. gitperoxide refuses it as unsupported. | Succeeds, removing the clone's repository and files. |
| `t_g2dir_clone_collide` | `safe()` | As `t_g2dir_clone`, the target writing `sub/f`, which the clone tracks. | git refuses: the untracked `sub/f` would be overwritten. gitperoxide refuses it as unsupported. | Succeeds: `sub/f` is overwritten and the clone's repository removed. |
| `t_g2dir_clone_collide` | `force()` | As above. | git overwrites the clone's `sub/f` and leaves its repository. gitperoxide refuses it as unsupported. | Overwrites `sub/f` and removes the clone's repository. |
| `st_g_M_dir`, `st_g_M_dir_empty` | `safe()` | A staged addition of a gitlink with a clone or an empty directory; the target adds `sub/x`. | git succeeds: the staged gitlink is dropped and `sub/x` written into the directory. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `st_dir_M_g` | `safe()` | A staged addition of `sub/x`; the target adds the gitlink `sub`. | git succeeds, keeps `sub/x` and drops the target's gitlink. gitperoxide refuses: the staged entry would be overwritten. | Fails; nothing changes. |
| `st_del_new_g` | `safe()` | A staged deletion of `sub/x`, the file left; the target adds the gitlink `sub`. | Refuses: the untracked `sub/x` would be removed. | Succeeds and removes `sub/x`. |
| `st_del_new_g` | `force()` | As above. | git: the index has the gitlink; `sub/x` stays in its directory. gitperoxide refuses it as unsupported. | `sub/x` is removed. |
| `rec_chg` | both | With `submodule.recurse` and `.gitmodules`, the target changes the gitlink of a clone. | git checks out the target's commit in the submodule and moves its repository into `.git/modules`. gitperoxide refuses it as unsupported. | Changes the index only. |
| `chg_symlink`, `g_to_file_link` | `safe()` | A symbolic link out of the worktree at a gitlink's path; the target changes the gitlink, or replaces it by a file. | git succeeds and replaces the link by the directory or the file. gitperoxide refuses: the path is not up to date. | Fails; nothing changes. |
| `rm_symlink` | `safe()` | A symbolic link at a gitlink's path; the target removes the gitlink. | git succeeds and leaves the link. gitperoxide refuses: the path is not up to date. | Fails; nothing changes. |
| `rm_symlink` | `force()` | As above. | The link stays. | The link is removed. |
| `g_rm_link_dir_parent` | `safe()` | The parent `p` of a gitlink `p/sub` replaced by a symbolic link to a directory outside the worktree; the target removes the gitlink. | git succeeds and changes nothing outside the worktree. gitperoxide refuses it as unsupported. | Fails; nothing changes. |

On filesystems that distinguish case (and on macOS with `core.ignorecase` false), git2 differs
from git where a file or symbolic link is at the path of a gitlink that the target adds, changes,
or has as `HEAD` has it. git replaces it by the gitlink's directory. With `force()`, git2 fails
and leaves the file (`add_file`, `add_ignored`, `chg_file`, `au_chg_file`, `same_file`,
`st_rmcached_file_Msame`), or succeeds and leaves the symbolic link (`add_symlink`,
`chg_symlink`); with `safe()`, it fails on the ignored file of `add_ignored`, which git replaces.
gitperoxide does what git does, except that it refuses `au_chg_file` and, with Safe,
`add_ignored`. Where the filesystem ignores case, git2 replaces the file or link as git does.

Where the filesystem ignores case, the worktree having `SUB` with an untracked file where the
target writes the gitlink `sub` that the index does not have, with `core.ignoreCase` true, also
differs: with `force()`, where the deletion of `HEAD`'s gitlink is staged
(`st_rmcached_case_Msame`) or a tracked file `sub` was replaced by `SUB/` (`t_file2g_case`, also
with `safe()`, which git refuses as not up to date). git takes `SUB` for the gitlink's directory
and leaves it; git2 replaces it by an empty `sub`. gitperoxide refuses it as unsupported.

Where the filesystem ignores case, `add_other_case` differs in both modes: the worktree has the
directory `SUB` where the target adds the gitlink `sub`, with `core.ignoreCase` true. git takes
`SUB` for the gitlink's directory and leaves it; git2 replaces it by `sub`. gitperoxide refuses
it: as an untracked file in the way with Safe, as unsupported with Force.

## Conversions

The scenarios `co6_*` check out files with line-ending and `ident` conversions. The local state
is the `.gitattributes` and configuration of the scenario; "both modes" means `safe()` and
`force()` alike. gitperoxide behaves as git, or refuses the scenario as unsupported where the
testsuite says so (filter drivers, `working-tree-encoding`, expanded `$Id$`, and settings and
attribute files that git reads in another way than gix).

| Scenario | Local state | git (and gitperoxide) | git2 |
|---|---|---|---|
| `co6_add_attributes`, `co6_eol_crlf`, `co6_text_auto_crlf_blob`, `co6_text_auto_lf_blob`, `co6_text_auto_nul_blob`, `co6_crlf_attribute`, `co6_text_crlf_blob`, `co6_ident_crlf`, `co6_long_line_2047` (both modes) | The target adds a `.gitattributes` whose attributes convert it to CRLF. | Writes the `.gitattributes` itself with CRLF, by its own attributes. | Writes it with LF, as it is in the blob. |
| `co6_crlf_unset`, `co6_text_unset` (both modes) | With `core.autocrlf=true`, the target adds a `.gitattributes` that turns conversion off. | Writes the `.gitattributes` with LF, by its own attributes. | Writes it with CRLF, by `core.autocrlf`. |
| `co6_nested_attributes` (both modes) | The target adds a root `.gitattributes` with `* text eol=crlf` and a `d/.gitattributes` with `* -text`. | Writes the root one with CRLF and `d/.gitattributes` with LF. | The other way round. |
| `co6_change_attributes`, `co6_attributes_change_unchanged_file`, `co6_touched_conversion_changes` (both modes, except the last with `safe()`, where only the `.gitattributes` differs) | The target changes `* -text` to `* text eol=crlf`, and changes or (with `force()`, a touched file) writes again a file. | Writes the `.gitattributes` and the files with CRLF. gitperoxide refuses the touched file of `co6_touched_conversion_changes` with `force()` as unsupported. | Writes them with LF, by the attributes from before the checkout. |
| `co6_worktree_attributes` (`safe()`) | The `.gitattributes` of the index has `* -text`, the worktree's `* text eol=crlf`; the target changes a file. | Writes the file with LF, by the index's `.gitattributes`. | Writes it with CRLF, by the worktree's. |
| `co6_long_line_2048`, `co6_long_line_2048_crlf` (both modes) | The target adds a `.gitattributes` with `* text eol=crlf` and a comment line of 2048 bytes. | Writes the `.gitattributes` with CRLF. gitperoxide refuses it as unsupported. | Writes it with LF. |
| `co6_written_as_lf` (`safe()`) | A file that git wrote with CRLF was changed to LF; the target changes it. | git refuses: the file is not up to date. gitperoxide succeeds, as git2 does. | Succeeds and writes the target's file. |
| `co6_written_as_lf_unchanged` (`force()`) | As `co6_written_as_lf`, the target keeps the file. | Writes the file again with CRLF, as its size differs. | Leaves it with LF. |
| `co6_ident_rewritten` (`safe()`) | A file that git wrote with `ident` has another id of the same length in its `$Id: <id> $`; the target changes it. | git refuses: the file is not up to date. gitperoxide succeeds, as git2 does. | Succeeds and writes the target's file. |
| `co6_ident_rewritten_kept` (`force()`) | As `co6_ident_rewritten`, the target keeps the file. | Writes the file again with its id. gitperoxide refuses it as unsupported. | Leaves it as it is. |
| `co6_touched_crlf` (`safe()`) | A file that git wrote with CRLF was only touched; the target changes it. | git refuses: the file is not up to date. gitperoxide succeeds, as git2 does. | Succeeds and writes the target's file. |
| `co6_encoding` (both modes) | The target applies `working-tree-encoding=UTF-16`. | Writes the files in UTF-16 with a byte order mark, the `.gitattributes` too. gitperoxide refuses it as unsupported. | Writes them as they are in the blobs. |
| `co6_encoding_without_value` (both modes) | The target applies `working-tree-encoding` without a value. | Fails; nothing changes. gitperoxide refuses it as unsupported. | Succeeds and writes the files as they are in the blobs. |
| `co6_ident_expanded_space` (both modes) | The target writes a file with `ident` whose blob has `$Id: foo bar $`. | Leaves it as it is. gitperoxide refuses it as unsupported. | Replaces it with the blob's id. |
| `co6_eol_bogus`, `co6_eol_without_value` (both modes) | `core.eol` is `bogus`, or has no value. | Ignores it and writes LF. gitperoxide refuses it as unsupported. | Writes CRLF. |
| `co6_attributes_bom`, `co6_index_attributes_bom` (both modes) | The `.gitattributes` blob starts with a byte order mark before `* text eol=crlf`. | Ignores the first line, which starts with the mark, and writes LF. gitperoxide refuses it as unsupported. | Applies it and writes CRLF. |
| `co6_attr_tree` (both modes) | `attr.tree` names a tree whose `.gitattributes` has `* text eol=crlf`; the index and the target have none. | Reads the attributes from that tree and writes CRLF. gitperoxide refuses it as unsupported. | Writes LF. |
| `co6_attributes_file_macro_use` (both modes) | `core.attributesFile` names a file whose line uses a macro that the root `.gitattributes` of the target defines. | Applies the macro and writes CRLF. gitperoxide does the same. | Writes LF. |
| `co6_attributes_file_nul` (both modes) | The global attribute file has a NUL in a comment line before `* text eol=crlf`. | Applies the line after it and writes CRLF. gitperoxide refuses it as unsupported. | Writes LF. |
| `co6_attributes_file_long_line` (both modes) | The global attribute file assigns `text eol=crlf` in a line of more than 2048 bytes. | Ignores the line and writes LF. gitperoxide refuses it as unsupported. | Applies it and writes CRLF. |
| `co6_attributes_file_quoted_macro` (both modes) | The global attribute file defines a macro in quotes, `"[attr]mine z" text eol=crlf`, and uses it. | Accepts the definition and writes CRLF. gitperoxide refuses it as unsupported. | Writes LF. |
| `co6_attributes_file_macro_again` (both modes) | The root `.gitattributes` of the target defines a macro of the global attribute file again, with `eol=lf` for `eol=crlf`. | Uses the definition of the root and writes LF. gitperoxide does the same. | Uses that of the global file and writes CRLF. |
| `co6_attributes_file_modified` (safe) | The global attribute file has `* text eol=crlf`, and the changed worktree file is what the target converts to. | Refuses, as the file has local changes. gitperoxide does the same. | Succeeds. |
| `co6_attributes_file_encoding` (both modes) | The global attribute file has `* working-tree-encoding=UTF-16`. | Writes UTF-16. gitperoxide refuses it as unsupported. | Writes the blob as it is. |
| `co6_attributes_file_touched` (force) | The global attribute file is tracked, has `* text eol=crlf` and only its modification time changed. | Writes it again, with CRLF. gitperoxide refuses it as unsupported. | Leaves it as it is. |

## Differences that depend on the platform

- **Filesystems that distinguish case** (Linux here): `git init` sets `core.ignorecase` to false,
  and git2 differs from git in more scenarios, mostly with `force()`. The same differences show
  on macOS when `core.ignorecase` is set to false, so they follow that setting rather than the
  platform.

  | Scenario | Local state | git | git2 `force()` |
  |---|---|---|---|
  | `order` | An untracked file `n` where the target adds `n/y`, and a staged `n.txt` that the target changes. | Succeeds: the untracked file is replaced by the directory. | Fails: the untracked file `n` stays, and the index has neither `n.txt` nor `n/y`. |
  | `symlink_parent_target_same`, `symlink_parent_target_changes`, `staged_deletion_symlink_parent_target_same`, `staged_deletion_symlink_parent_target_changes`, `unmerged_symlink_parent_target_changes` | The directory of a tracked file replaced by a symbolic link to a directory outside the worktree. | Succeeds: the link is replaced by a directory with the target's files. | Succeeds, but the link stays and the target's file is not in the worktree. |
  | `symlink_at_tracked_path_target_same`, `symlink_at_tracked_path_target_changes` | A tracked file replaced by a symbolic link. | Succeeds: the link is replaced by the target's file. | Fails; the link stays. |
  | `symlink_at_new_parent`, `symlink_at_new_parent_with_file_outside` | An untracked symbolic link where the target adds a file under it. | Succeeds: the link is replaced by a directory with the target's file. gitperoxide refuses it as unsupported, as the link points to a directory. | Succeeds, but the link stays and the target's file is not in the worktree. |
  | `executable_bits_of_others`, `executable_bits_of_others_racy` (also with `safe()`) | Files whose group has the executable bit (`0654`); the target changes one of them. | Succeeds: the changed file is created again, with the permissions `0644`. | Succeeds, but keeps the permissions `0654` of the changed file. |
  | `untracked_link_at_new_file` | An untracked symbolic link out of the worktree where the target adds a file. | Succeeds: the link is replaced by the target's file. | Succeeds, but the link stays and the target's file is not in the worktree. |
  | `staged_deletion_link_target_same`, `staged_deletion_link_target_changes` | Staged deletion, a symbolic link out of the worktree left at the path; the target has the path. | Succeeds: the link is replaced by the target's file. | Fails; the link stays and the index stays without the entry. |
  | `unmerged_link_target_changes` | An unmerged path replaced by a symbolic link out of the worktree; the target has the path. | Succeeds: the link is replaced by the target's file. | Fails; the link and the unmerged entries stay. |

  The comparison looks at the worktree only, not at the directory outside it.

- **Filesystems that distinguish case**, for directories in the way of files: git2 does not
  replace a directory with anything in it by a file, where git does. It fails, leaves the
  directory and keeps the index entries of the paths below it, where the scenario above does not
  already differ.

  | Scenario | Local state | git | git2 |
  |---|---|---|---|
  | `df_dir_to_file_ignored`, `df_dir_to_file_ignored_directory`, `df_dir_to_file_empty_dir` (both modes) | The directory `d` of a tracked `d/x` holds an ignored file, an ignored directory or an empty directory; the target replaces `d` by a file. | Succeeds: the directory is replaced by the file. gitperoxide refuses the ignored ones with Safe, as untracked files that would be lost. | Fails. |
  | `df_staged_addition_dir_to_file` (`safe()`) | Staged addition of `d/y` next to a tracked `d/x`; the target replaces `d` by a file. | Succeeds and drops the staged addition. gitperoxide refuses: the staged entry would be overwritten. | Fails. |
  | `df_dir_to_file_untracked`, `df_dir_to_file_untracked_nested`, `df_dir_to_file_ignored_and_untracked`, `df_dir_to_file_nested_repo`, `df_dir_to_file_untracked_link`, `df_tracked_dir_below_new_file`, `df_order_changed_and_untracked`, `df_order_untracked_dot`, `df_order_untracked_dash`, `df_order_untracked_zero`, `df_order_new_file_dir_dot` (`force()`) | A directory in the way of a file of the target holds untracked or ignored files, a repository or a symbolic link. | Succeeds and replaces the directory with the file, or stops at the directory that cannot be written. gitperoxide refuses the repository as unsupported. | Fails, or stops before removing the directory. |

- **Depending on the order in which the filesystem lists a directory**: `df_fail_one`,
  `df_fail_first_of_two` and `df_fail_second_of_two` with `force()`. git removes the entries of
  the directory in the way in listing order and stops at the directory that cannot be written;
  git2 removes none of them. Whether git removes some entries first depends on that order, which
  on ext4 follows a hash seeded per filesystem, so the test leaves these runs out. The testsuite
  checks that gitperoxide removes only what git removes, whatever the order.

- **Filesystems that ignore case** (macOS here), with names that APFS takes for the same and that
  differ in more than case: `ſ` (long s) and `s`, `ß` (sharp s) and `ss`. The
  `fold_*` scenarios replace one of them by a directory with the other name, or the other way
  round, with `core.ignoreCase` true, and the `fold_*_case_off` scenarios with it false. They
  are defined on Unix only.

  | Scenario | git | git2 |
  |---|---|---|
  | All `fold_*` scenarios, with `safe()`, except `fold_new_long_s_over_dir_case_off` | Refuses: the file or directory of the other name is in the way. | Succeeds and replaces it, or with `core.ignoreCase` false and untracked files in the directory, fails after removing the tracked file. |
  | `fold_dir_to_long_s_untracked_case_off`, `fold_dir_to_sharp_s_untracked_case_off`, `fold_new_long_s_over_dir_case_off`, with `force()` | Succeeds and replaces the directory with the file. | Fails and leaves the directory. |

  `df_tracked_dir_below_new_file` differs with `safe()` here only: git refuses (gitperoxide too,
  saying that untracked files would be lost where git says the path is not up to date), and
  git2 replaces the directory `d` with its untracked file by the target's file.

- **Windows**: `6b` does not differ: git, too, succeeds and overwrites the edit, as git2 does.
  The edit shows only in the status change time, which Git for Windows does not use to detect
  it.

  `symlinks_off_target_changes`, `symlinks_off_link_removed` and `symlinks_off_converted` do not
  differ either: on Windows, git2 succeeds as git does (seen on the Windows runner of the CI).

  `df_tracked_dir_target_removes_empty` with `force()` does not differ either: Git for Windows
  removes the empty directory at the removed path, as git2 does (seen on the Windows runner of
  the CI). gitperoxide leaves it there and reports the path in `Outcome::not_removed`.

  `co6_text_native` (both modes) differs here only: the target adds a `.gitattributes` with
  `* text`, and the native line endings are CRLF. git (and gitperoxide) writes the
  `.gitattributes` itself with CRLF, by its own attributes, and git2 writes it with LF, as it is
  in the blob (seen on the Windows runner of the CI).

- **Filesystems that distinguish case**, again: `staged_file_target_dir` does not differ with
  `safe()`. With `core.ignorecase` false, git refuses it too ("Untracked working tree file 's'
  would be overwritten"), and git2 fails as in the table. gitperoxide refuses it either way.

## Switching branches

`checkout::switch` and `checkout::detach` check out the index and the worktree with the same code
as `checkout::tree`, so the tables above hold for them, against git2's `checkout_tree` followed
by `Repository::set_head` or `set_head_detached`. They are not run with git2 again. What git2
writes to `HEAD` and its reflog is not compared: `set_head` names the old branch after following
one symbolic ref only, and writes `unknown` where no identity is configured.

Where gitperoxide differs from `git switch` itself, it refuses where git does not, or writes less
than git. The scenarios are in `gitperoxide-testsuite` (`tests/switch.rs`):

- A `HEAD.lock` that exists fails the switch before anything changes. git checks out the tree and
  then fails to update `HEAD`.
- Where a file cannot be written, the index and `HEAD` are left as they were. git writes the index,
  `HEAD` and the reflog all the same.
- The committer is refused where git would make one up from the login and host names, or remove
  characters from it, and so is a `GIT_COMMITTER_DATE` other than `@<seconds> <offset>`, an empty
  one included, for which git takes the current time.
- A reflog of `HEAD` that is not a regular file, or below a parent that is not a directory, is
  refused. git skips an empty directory there, and fails after the checkout otherwise.
- `AUTO_MERGE`, which git removes as a ref, `MERGE_AUTOSTASH`, of which git makes a stash entry,
  and, for `switch`, the reflog of an unborn branch that `HEAD` leaves, which git removes, are
  refused.
- Operation files are refused without being read: git lets an unreadable `CHERRY_PICK_HEAD` or
  `REVERT_HEAD` pass, a `MERGE_HEAD` that is a dangling symbolic link, and a `sequencer/todo`
  whose first command is neither a pick nor a revert. A `sequencer/todo` is reported as
  `Operation::Sequencer`, where git says cherry-picking or reverting from its first command.
- A branch is in use by another worktree also where the name it has after following its symbolic
  refs is used, where `BISECT_START` names it without a `BISECT_LOG`, and where the current
  worktree's `HEAD` already leads to it; git compares the name as given, reads `BISECT_START`
  during a bisection only, and skips the check in the last case. The main worktree is left out
  only where `core.bare` is explicitly true in the configuration of the repository; git also
  reads `core.bare` from the main worktree's `config.worktree`.
- A branch named only with four or more hexadecimal digits is in use where another worktree
  rebases or bisects from an id, which git compares abbreviated, at a length that depends on the
  repository.
- Another worktree whose `HEAD` is a symbolic link, or leads to a ref of that worktree (such as
  below `refs/worktree/`), is refused as unsupported; git reads them and may find the branch in
  use.
- A `HEAD` that leads to an object that is not a commit, or through more symbolic refs than git
  follows, fails with `Error::Head`; git switches from an empty tree. So does a branch that `HEAD`
  leads to whose value changed between the checks and the locking of `HEAD`.
