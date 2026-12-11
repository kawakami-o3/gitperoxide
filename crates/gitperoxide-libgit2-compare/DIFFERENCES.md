# Differences between libgit2 and git in checkouts with local changes

gitperoxide's `checkout::tree` follows git: `Mode::Safe` behaves as `git read-tree -m -u <HEAD> <tree>`
and `Mode::Force` as `git read-tree --reset -u <tree>`. Programs moving from git2 may rely on
`CheckoutBuilder::safe()` and `CheckoutBuilder::force()` instead. This file lists where those two
differ from git, so that such programs know where gitperoxide behaves differently from what they
had.

The list comes from the test in `tests/local_changes.rs`, which runs every checkout scenario with
local changes of `gitperoxide-testsuite` (`src/local_changes.rs`) in a SHA-1 repository, once with
git 2.54 and once with git2 0.20.4 (libgit2 1.9.7, `Repository::checkout_tree` with the target
commit, which writes the index and leaves `HEAD` alone). It compares whether the checkout
succeeded, `git ls-files -s` afterwards, and the files in the worktree. The test fails if the
scenarios that differ are not exactly the ones below. Everything here was observed in those runs;
nothing is taken from libgit2's documentation.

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
| `staged_file_target_dir` | Staged addition of the file `s`; the target adds `s/x`. | Succeeds: the staged entry is dropped and `s/x` is written. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `staged_dir_target_file` | Staged addition of `s/x`; the target adds the file `s`. | Succeeds: the staged entry is dropped and `s` is written. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `intent_to_add_empty_target`, `intent_to_add_empty_target_head_file` | An intent-to-add entry where the target has an empty file. | Succeeds and keeps the intent-to-add entry. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `dir_at_file_target_removes` | A tracked file replaced by a directory with a file in it; the target removes the path. | Refuses: the untracked files in the directory would be lost. gitperoxide refuses it as unsupported. | Succeeds, but leaves the index entry of the removed path. |
| `symlinks_off_target_changes`, `symlinks_off_link_removed` | With `core.symlinks=false`, a symbolic link that git wrote as a regular file with the link's target; the target changes (`symlinks_off_target_changes`) or removes (`symlinks_off_link_removed`) the link. | Succeeds: the file is unchanged, so it is replaced or removed. | Fails; nothing changes. |
| `symlinks_off_converted` | As `symlinks_off_target_changes`, with an `ident` attribute for the link's path. | Succeeds. gitperoxide refuses it as unsupported. | Fails; nothing changes. |
| `link_target_changes_in_worktree` | A symbolic link pointed to the target's link target in the worktree; the target changes the link. | Refuses: the link is not up to date. | Succeeds: the index takes the target's entry. |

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
| `dir_at_file_target_removes` | A tracked file replaced by a directory with a file in it; the target removes the path. | git succeeds, removes the entry and leaves the directory. gitperoxide refuses it as unsupported. | Succeeds, but leaves the index entry of the removed path. |
| `staged_deletion_link_target_removes` | Staged deletion, a symbolic link out of the worktree left at the path; the target removes it. | The link stays, untracked. | The link is removed. |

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
  | `executable_bits_of_others` (also with `safe()`) | Files whose group and others have the executable bit (`0654`); the target changes one of them. | Succeeds: the changed file is created again, with the permissions `0644`. | Succeeds, but keeps the permissions `0654` of the changed file. |
  | `untracked_link_at_new_file` | An untracked symbolic link out of the worktree where the target adds a file. | Succeeds: the link is replaced by the target's file. | Succeeds, but the link stays and the target's file is not in the worktree. |
  | `staged_deletion_link_target_same`, `staged_deletion_link_target_changes` | Staged deletion, a symbolic link out of the worktree left at the path; the target has the path. | Succeeds: the link is replaced by the target's file. | Fails; the link stays and the index stays without the entry. |
  | `unmerged_link_target_changes` | An unmerged path replaced by a symbolic link out of the worktree; the target has the path. | Succeeds: the link is replaced by the target's file. | Fails; the link and the unmerged entries stay. |

  The comparison looks at the worktree only, not at the directory outside it.

- **Windows**: `6b` does not differ: git, too, succeeds and overwrites the edit, as git2 does.
  The edit shows only in the status change time, which Git for Windows does not use to detect
  it.

  `symlinks_off_target_changes`, `symlinks_off_link_removed` and `symlinks_off_converted` do not
  differ either: on Windows, git2 succeeds as git does (seen on the Windows runner of the CI).

- **Filesystems that distinguish case**, again: `staged_file_target_dir` does not differ with
  `safe()`. With `core.ignorecase` false, git refuses it too ("Untracked working tree file 's'
  would be overwritten"), and git2 fails as in the table. gitperoxide refuses it as unsupported
  either way.
