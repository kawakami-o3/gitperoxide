//! Checkout into an existing worktree.
//!
//! [`tree()`] moves the index and the worktree from the tree of `HEAD` to another tree, with
//! the two-way merge of `git read-tree -m -u <HEAD> <tree>` ([`Mode::Safe`]) or the reset of
//! `git read-tree --reset -u <tree>` ([`Mode::Force`]). `HEAD` itself is not changed.
//!
//! [`switch()`] and [`detach()`] check out the tree of a commit in the same way, from the tree of
//! `HEAD` (an empty tree if its branch is unborn), and then make `HEAD` refer to a branch, like
//! `git switch <branch>`, or set it to the commit, like `git switch --detach <commit>`. With
//! [`Mode::Force`], they do what `git switch --force` does. See
//! [Switching branches](#switching-branches).
//!
//! [`restore()`] restores only selected files, from the index or from a tree, like `git restore`.
//! See [Restoring files](#restoring-files). The other sections are about checking out whole trees.
//!
//! # Local changes
//!
//! Local changes are differences of the index from `HEAD`, of the worktree from the index, and
//! files that are not tracked at paths the target tree adds. Each path is decided from its entry
//! in `HEAD`, in the index and in the target tree, and from whether its file is unchanged,
//! modified or missing; modifications that keep the file's size and modification time are found
//! by the content, and a file that was only touched counts as unchanged.
//!
//! - [`Mode::Safe`] follows git's two-way merge. Staged changes and changes in the worktree are
//!   kept where the target tree has the path as `HEAD` has it, or as the index has it. A path
//!   whose index entry matches `HEAD` takes the target's version if its file is unchanged or
//!   missing. Everything else that would lose a change is refused with [`Error::LocalChanges`],
//!   which lists every such path. An index with unmerged entries is refused with
//!   [`Error::Unmerged`].
//! - [`Mode::Force`] follows `git read-tree --reset -u`: the index becomes the target tree, and
//!   files are written or removed accordingly, including files only the index has. Files that
//!   are not tracked, or ignored, at paths of the target tree are replaced, as are files and
//!   symbolic links at their parent directories; a symbolic link is removed itself, never
//!   followed. As with git, an entry marked assume-unchanged whose file was modified is refused
//!   with [`Error::LocalChanges`] if the target tree changes or removes it.
//!
//! Unlike git, Safe refuses ignored files in the way as it refuses files that are not tracked.
//!
//! # Files and directories
//!
//! A path may be a file on one side and a directory on the other, in `HEAD`, the index, the
//! target tree or the worktree. A directory in the way of a file that the target tree writes
//! (the directory of `HEAD`'s `d/x` where the target has the file `d`, an untracked directory
//! at a new file's path, or a directory at a tracked file's path) is replaced:
//!
//! - [`Mode::Safe`] replaces it only if nothing but directories remains in it once the files of
//!   removed paths are gone. Otherwise it refuses with
//!   [`LocalChangeKind::WouldLoseUntracked`], also for ignored files, which git removes.
//! - [`Mode::Force`] removes its content, untracked and ignored files alike, as git does.
//!   Symbolic links in it are removed themselves, never followed.
//!
//! A directory at a tracked file's path is a modification of that file. Where the target tree
//! removes the path, Safe refuses, and Force leaves the directory, reports the path in
//! [`Outcome::not_removed`] and removes the entry, as git does. A directory at a path whose
//! deletion is staged is left as it is where the target tree removes the path too, unless Safe
//! would lose files in it.
//!
//! Where the index already has a file in place of a directory of `HEAD` or the other way round,
//! the worktree that matches the index is not in the way. Safe refuses to drop staged entries
//! that the target's files and directories leave no room for, such as a staged `d/y` where the
//! target has the file `d`, which git drops; Force discards them, as git does.
//!
//! The content of a directory to replace is listed with `lstat` while the checkout is checked,
//! and only what was listed is removed, in the order git removes it. Each directory is read
//! again before anything in it is removed; if it changed, or if an entry cannot be removed, the
//! checkout stops there with [`Error::Write`], before any file is written, so it never removes
//! more than git does. A directory that cannot be read fails the checkout with
//! [`Error::Worktree`] before anything is changed.
//!
//! # Executable files and symbolic links
//!
//! Regular files (`100644`), executable files (`100755`) and symbolic links (`120000`) are
//! checked out. Entries are equal if their ids and modes are, so a change of the mode alone is a
//! change like any other. In the worktree, a file whose owner's executable bit differs from the
//! entry, a symbolic link where the entry has a file, and a file where it has a symbolic link,
//! are modifications. `core.fileMode` and `core.symlinks` apply as they do for git: without the
//! first, executable bits are not compared; without the second, a regular file with the link's
//! target as its content is an unchanged symbolic link, and so is a symbolic link to the same
//! target.
//!
//! Files are written as git writes them: what is at the path is removed and a new file is
//! created, also when only the mode changes, so other hard links keep their content and
//! permissions. Executable files are created with the permissions `0777` and other files with
//! `0666`, both reduced by the umask, whatever `core.fileMode` says. Symbolic links are created
//! with the blob as their target, or, with `core.symlinks=false`, written as regular files with
//! that content, without conversion. Symbolic links in the worktree are never followed, neither
//! when writing nor when removing.
//!
//! # Conversions
//!
//! Regular and executable files are written converted as git 2.98 converts them: line endings by
//! the `text`, `eol` and `crlf` attributes, `core.autocrlf` and `core.eol`, and `$Id$` by the
//! `ident` attribute. gix's filter pipeline makes the conversions, which give the bytes that git
//! writes. As with git, the attributes of a file to write come from the `.gitattributes` files of
//! the index after the checkout, and from those of the worktree in directories where that index
//! has none, such as untracked or ignored ones; a `.gitattributes` changed only in the worktree
//! has no effect where the index has one. A file that the checkout does not write is not written
//! again because the target tree changes the attributes, as with git. A `filter` attribute that
//! names no filter driver of the configuration, has no value or is unset does nothing, as with
//! git, so the pointer files of Git LFS are written as they are where git-lfs is not configured.
//!
//! Local changes are found as git finds them, with the attributes of the index and of the worktree,
//! the worktree first: a file is unchanged if it converts to its blob. As with `git switch`, a
//! checkout writes over such a file, or removes it, even if git writes other bytes for the blob,
//! such as other line endings or another id in `$Id$`: `git status` does not show it as changed.
//! Files marked assume-unchanged are the exception, which git compares by their metadata alone:
//! they are unchanged only if they have the bytes that git writes for their blob, raw or converted.
//! With [`Mode::Force`], a touched file that the target tree has as the index has it is kept only
//! if it has the bytes that git writes again for it with the attributes after the checkout. A
//! checkout that writes, removes or replaces a `.gitattributes` sets the size of kept entries that
//! may have changed under the new attributes to zero ("smudges" them), so that `git status`
//! compares their content and shows a change that git shows; this smudges more entries than git,
//! which compares some of them again.
//!
//! The conversion settings are read from the configuration of the [`gix::Repository`] passed in:
//! the files and environment that the options it was opened with let it read. A repository
//! opened with isolated options reads neither the system nor the global configuration, nor the
//! files that `include.path` and `includeIf` name, nor configuration from the environment (`git
//! -c`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`). It does not see a `core.autocrlf=true` or a
//! `filter.lfs` there, such as the ones of Git for Windows, and writes files as git would
//! without them.
//!
//! The global attribute file applies as with git: the one that `core.attributesFile` names, where
//! a relative path is one from the root of the worktree and an empty value means none, and
//! otherwise `$XDG_CONFIG_HOME/git/attributes` (or `~/.config/git/attributes`), if the options that
//! the repository was opened with let gix read the attributes of the user.
//!
//! The system attribute file is in the directory that git is installed in, and gitperoxide does not
//! run git to find it. On Windows, that of Git for Windows applies where gix reads it: with options
//! that let it read system attributes, and without `GIT_ATTR_NOSYSTEM` in the environment.
//! Elsewhere, no system file applies: `/etc/gitattributes`, `/usr/local/etc/gitattributes` and
//! `/opt/homebrew/etc/gitattributes` are refused if they may change what is written (see below).
//! A repository opened with isolated options uses neither these files nor the default global one,
//! and does not check them.
//!
//! No filter driver runs unless the caller allows it with [`Prepare::run_filters()`] (see
//! [Filter drivers](#filter-drivers)), and the checkout runs no other program: gix-status and
//! the pipeline that writes files run on a copy of the repository without `filter` sections in
//! its configuration. Files to which a filter driver of the configuration applies are refused
//! otherwise (see below). On Windows, gix itself may run `git --exec-path` to find where the
//! system configuration and attribute files of Git for Windows are, when the options it was
//! opened with let it read them and it does not find them otherwise.
//!
//! # Filter drivers
//!
//! With [`Prepare::run_filters()`], the filter drivers of the configuration (`filter.<name>.*`,
//! read as the other settings are) run for the files whose `filter` attribute names them
//! exactly, as git runs them: `filter.<name>.process` once for the checkout, speaking the
//! long-running filter protocol with delayed output, or `smudge` and `clean` once per file. A
//! command runs through the shell where it needs one, in the root of the worktree, with `%f`
//! replaced by the quoted path, and with the variables of the repository that git sets for it;
//! variables such as `GIT_DIR` that the caller's environment has for another repository are not
//! passed on. A `process` gets `ref` and `treeish` as git sends them: the branch and the commit
//! for [`switch()`], the commit for [`detach()`], neither for [`tree()`]. For [`restore()`], these
//! are neither if it restores from the index, `HEAD`'s branch (`HEAD` if it is detached) and commit
//! for `HEAD`, and only the commit or tree for [`Restore::source()`].
//!
//! Unlike git, which converts each file as it writes it, every driver runs before the first
//! change, into temporary files in the git directory that are removed afterwards. So a failure
//! changes nothing, and an interrupted checkout stops the drivers that run and changes nothing.
//! A driver configured as a program with arguments, such as `git-lfs filter-process`, is
//! started without a shell, as git for Windows starts it, and is the process that is killed.
//! A command that needs a shell, such as one with `;`, a pipe or `$`, or whose `%f` path has a
//! `'` or a `!`, runs in `sh`, which is what is killed: the programs it starts keep running until
//! they next use their input or output, which are closed. The temporary files are removed on every way out except a killed process,
//! which leaves a `gitperoxide-filter-*` directory in the git directory.
//! Once the drivers ran, which takes as long as their downloads, each path that the checkout
//! removes, writes or replaces, and its parents, is compared with what `lstat` found before the
//! worktree was compared with the index; if one changed meanwhile, the checkout stops with
//! [`Error::ChangedMeanwhile`], changing nothing.
//!
//! A driver that `filter.<name>.required` marks as required fails the checkout with
//! [`Error::Filter`] where it cannot start, exits with another status than 0, answers `error`
//! or `abort`, breaks the protocol, does not return a delayed file, or has no command for the
//! conversion. The error names the path and the driver, never the command, which may hold
//! secrets. A driver that is not required leaves the file unconverted (with the line endings
//! and `ident` applied), as git writes it, and the file is reported in
//! [`Outcome::unfiltered`]; git does not tell about files after an `abort`, or that a process
//! did not return. A file to which no command of a driver that is not required applies is
//! written unconverted without a report, as with git.
//!
//! Local changes of the files a driver converts are found as git finds them, with `clean`:
//! gix-status runs no driver, so where it finds such a file changed, or as its blob, the file is
//! cleaned and compared with the blob. `clean` runs only where the result changes what the checkout
//! does: with [`Mode::Safe`] for a file whose index entry is the one of `HEAD` and that the target
//! tree changes or removes, with [`Mode::Force`] for one marked assume-unchanged that the target
//! tree changes. It runs for files with real changes too, as only its output tells, and where a
//! required one fails, the checkout stops. `git switch` also cleans the files it keeps and stops if
//! a required `clean` fails for one of them; gitperoxide does not. A file whose executable bit
//! changed is changed without running `clean`, as with git, and so is one marked assume-unchanged
//! whose size changed. With [`Mode::Force`], a touched file that a driver converts is written
//! again, as git writes it; a file that was not touched is kept, as with git, even if it holds a
//! Git LFS pointer.
//!
//! Git LFS works this way where its driver is in the configuration the repository is opened
//! with, such as `filter.lfs.process = git-lfs filter-process` and `filter.lfs.required =
//! true`, which `git lfs install` writes to the global configuration; isolated options do not
//! read that. `git-lfs` reads `.lfsconfig` while it converts, and git writes that file before
//! the files after it, so a checkout that changes what `git-lfs` reads from it is refused (see
//! below). Pushes refuse the `pre-push` hook that Git LFS installs: run `git lfs push` before a
//! push with [`push::Prepare::skip_hooks()`](crate::push::Prepare::skip_hooks). A file that
//! was not touched keeps its pointer even with [`Mode::Force`]; remove it first, or run `git lfs
//! pull`.
//!
//! What allowing drivers allows, and what the caller should know:
//!
//! - A driver is any program the configuration names, with the caller's rights. Credentials
//!   given to gitperoxide are not passed to it: `git-lfs` runs its own credential helpers, which
//!   may show a window or ask at a terminal (set `GIT_TERMINAL_PROMPT=0` in an application
//!   started from one), and asks the server that `lfs.url` names, which the repository's
//!   `.lfsconfig` may point to another host.
//! - Drivers are found in the application's `PATH`, which on macOS lacks `/opt/homebrew/bin`
//!   for an application started from the Finder; `git-lfs` also needs `git` there. It reads
//!   the configuration itself: settings that the application changed in memory, or isolated
//!   options, do not reach it. It installs hooks in `.git/hooks` and writes to `.git/config`.
//! - `git-lfs` returns pointers as a success where `lfs.fetchexclude`, `lfs.fetchinclude`,
//!   `lfs.skipdownloaderrors` or `GIT_LFS_SKIP_SMUDGE` say so, which gitperoxide cannot tell,
//!   as with git. The reason a driver failed is only in its standard error, which is the
//!   application's.
//! - Without an interrupt, there is no limit on how long a driver is waited for: `git-lfs`
//!   retries a server that does not answer every 30 seconds. Set `should_interrupt` to stop.
//! - The index lock is held while drivers run, and so is `HEAD.lock` by [`switch()`], [`detach()`]
//!   and what else moves `HEAD` with its worktree, such as a [`pull`](mod@crate::pull). The
//!   converted files take disk space in the git directory until they are copied.
//! - An application whose main program is not written in Rust should ignore `SIGPIPE`: writing
//!   to a driver that died may end the process otherwise.
//!
//! # Hooks
//!
//! gitperoxide does not run hooks. A checkout fails with [`Error::Unsupported`] before anything is
//! changed if git would run one, unless [`Prepare::skip_hooks()`] is used, with which it goes on
//! without them:
//!
//! - for [`tree()`], a `post-index-change` hook, as for `git read-tree`
//! - for [`switch()`] and [`detach()`], a `post-index-change`, `reference-transaction` or
//!   `post-checkout` hook, also where `HEAD` stays where it is, as for `git switch`
//! - for [`restore()`], a `post-checkout` hook, and a `post-index-change` hook unless it only
//!   restores the worktree from a tree, as for `git restore`; see [`Restore::skip_hooks()`]
//!
//! Hooks are looked for with the configuration that the repository was opened with: one opened
//! with [`gix::open::Options::isolated()`] does not tell of hooks of the global configuration or
//! of included files. A checkout is also refused where the settings of hooks do not tell whether
//! there is one: those on which git fails, `core.hooksPath` below `%(prefix)/`, and any
//! `includeIf "worktree:"` or `includeIf "hostname:"`, which may lead to hooks.
//!
//! They are looked for once, before the checkout. A hook that appears while it runs is neither run
//! nor reported, though git would run it: one that comes with the files of the target tree (a
//! relative `core.hooksPath`), or one that a filter driver installs.
//!
//! The latter is what Git LFS does: `git lfs install` installs a `post-checkout` hook, and so does
//! `git-lfs` where it converts files. So in a repository with Git LFS, a first [`switch()`] may
//! succeed, and later ones need [`Prepare::skip_hooks()`]. The hook only makes files with the
//! `lockable` attribute read-only. An application that uses locks can run `git lfs post-checkout
//! <old> <new> 1` after the switch, where `<old>` is the commit of `HEAD` before it (the null id
//! if it was unborn). It also keeps a [`restore()`] from running without [`Restore::skip_hooks()`];
//! the last argument is `0` then, and both commits are the one of `HEAD`.
//!
//! # Submodules
//!
//! Submodules (gitlinks, `160000`) are checked out as git checks them out without
//! `submodule.recurse` or `--recurse-submodules`: their index entries change, and the files in a
//! submodule's directory are neither written nor removed, except where the target tree replaces
//! the submodule (below). Its `.git`, the commit it has checked out and its repository in
//! `.git/modules` are never read, written or removed. The commit of a gitlink need not be in the
//! repository.
//!
//! `submodule.recurse` is read from the configuration of the [`gix::Repository`] passed in: the
//! files and environment that the options it was opened with let it read, with the includes
//! they allow. `git -c` (`GIT_CONFIG_PARAMETERS`) is not read, and a repository opened with
//! isolated options reads neither the global and system files nor includes. git may then update
//! submodules where gitperoxide does not see the setting. To never hide more than git in that
//! case, a submodule that the checkout writes into the index where the index has none at its
//! path (whatever `HEAD` has: the directory of a submodule whose deletion is staged is shown as
//! untracked) is refused where the worktree has a directory at its path with anything in it
//! that the checkout does not remove:
//! git updating the submodule refuses such a directory without a repository of its own, which
//! keeps its files shown as untracked, and whether a repository in it is at the submodule's
//! commit is not known without reading it.
//!
//! - The directory at a submodule's path counts as unchanged, whatever it holds. Nothing at the
//!   path counts as missing, and a file or symbolic link as a modification, as for a file.
//! - Writing a submodule creates its directory where there is none, after removing a file or
//!   symbolic link at its path, and leaves a directory that is there as it is. For a submodule
//!   that the index does not have, that directory holds nothing but directories and the files of
//!   index entries that the checkout removes (see above).
//! - Removing a submodule removes its directory only if it is empty. A directory with anything in
//!   it, such as a checked-out submodule, and a file or symbolic link at its path remain, and are
//!   reported in [`Outcome::not_removed`], as git warns about them; the index no longer has the
//!   entry.
//! - Where the target tree replaces a submodule by a file or symbolic link, or replaces a
//!   directory that holds one by a file, its directory is replaced as other directories are (see
//!   above): Safe refuses if anything but directories is in it, and Force if a `.git` is in it.
//!   git removes the submodule with its repository in both modes.
//! - Where the target tree has a file below a submodule that it removes, the submodule's directory
//!   must be missing or empty, as git writes into the submodule otherwise.
//!
//! Unlike git, Safe refuses a file or symbolic link at the path of a submodule that the target
//! tree changes or removes ([`LocalChangeKind::NotUpToDate`]), which git removes or leaves, and
//! both modes refuse one marked assume-unchanged.
//!
//! # What is not supported
//!
//! The following are refused with [`Error::Unsupported`] before anything is changed, in both
//! modes:
//!
//! - a tracked path (of `HEAD` or the index) whose worktree has anything else than a regular
//!   file, a directory or a symbolic link at it (off Unix, anything else than a regular file or
//!   a directory), or something other than a directory at one of its parents, unless the index
//!   explains it as above
//! - with [`Mode::Force`], a symbolic link to a directory in the way of a parent of a path the
//!   target tree adds, or a symbolic link of the index in the way of such a path; off Unix, a
//!   symbolic link at such a path or in the way of a parent
//! - a file of `HEAD` or the index that is a directory in the worktree, without index entries
//!   below it, where the target tree adds a path below it (git writes into the directory)
//! - a directory to replace that holds something other than files, directories and symbolic
//!   links, or off Unix, a symbolic link or a reparse point, or is a reparse point itself; with
//!   [`Mode::Force`], one that holds a directory or file named `.git` in any case, which may be
//!   a repository
//! - a file in one of `HEAD`, the index and the target tree, and a directory in another, whose
//!   names differ but are the same once lowercased and precomposed (`Foo` and `foo/bar`),
//!   whatever `core.ignoreCase` says; with [`Mode::Force`], a change between a file and a
//!   directory where the index has unmerged entries at that name or below it
//! - an intent-to-add entry at a path where `HEAD` or the target tree has an empty file
//! - with `core.ignoreCase`, paths of the target tree whose directory exists in another case, or
//!   that differ only in case from a path that exists, other than a file renamed to a name that
//!   differs only in case; with `core.ignoreCase` or `core.precomposeUnicode`, paths of the
//!   target tree, or of the index after the checkout, that the filesystem would treat as the same
//!   path
//! - other modes than `100644`, `100755`, `120000` and `160000` in `HEAD`, the index or the
//!   target tree
//! - submodules while `submodule.recurse` is set to anything but false: git then updates what is
//!   in them
//! - a submodule that the target tree removes and has a file below, where the submodule's
//!   directory has anything in it, or where only the index has the submodule and the worktree a
//!   directory at its path (git writes into the submodule); with [`Mode::Force`], one where a
//!   file or symbolic link is at its path
//! - with [`Mode::Force`], an unmerged submodule
//! - a submodule that the checkout writes where the index has none, whatever `HEAD` has, and the
//!   worktree has a directory at its path that holds, at any depth, a `.git`, or a file or
//!   symbolic link other than one of an index entry that the checkout removes (git leaves it as
//!   it is without `submodule.recurse`, but updates the submodule with it, which gitperoxide may
//!   not see), or where the worktree has a directory of another case only, which a filesystem
//!   that ignores case takes for the submodule's
//! - a submodule whose name differs from another path's only in case or Unicode composition,
//!   whatever `core.ignoreCase` says; with [`Mode::Force`], a new submodule where the worktree has
//!   a directory of another case only (Safe refuses it as an untracked file in the way)
//! - off Unix, the directory of a submodule to remove, or to write where the index has none, that
//!   is a reparse point
//! - off Unix, executable files unless `core.fileMode` is false, and symbolic links unless
//!   `core.symlinks` is set to false: gix reads no executable bits there, and creates symbolic
//!   links in two ways that git does not
//! - symbolic links in `HEAD`, the index or the target tree whose name starts with `.` or has
//!   `~` or characters other than ASCII, which covers `.gitattributes`, `.gitignore`,
//!   `.mailmap` and the names a filesystem may take for them: git does not read those files
//!   through a symbolic link, and gix may
//! - a `.gitattributes` in the worktree that is a symbolic link, in the root or in a directory of
//!   a path of the checkout, for the same reason
//! - a symbolic link to write whose path a filesystem may take for a directory of another path of
//!   the checkout, such as `A` and `a/x`, whatever `core.ignoreCase` says
//! - sparse checkout, entries marked skip-worktree, sparse indexes, and
//!   `extensions.compatObjectFormat`
//! - a hook that git would run, or settings of hooks that do not tell whether there is one,
//!   without [`Prepare::skip_hooks()`] (see [Hooks](#hooks))
//! - refs or objects stored in another format than files (`extensions.refStorage` and
//!   `extensions.objectStorage`, or `GIT_REF_STORAGE_FORMAT`, `GIT_REFERENCE_BACKEND` and
//!   `GIT_OBJECT_STORAGE_FORMAT`), which gix does not read
//! - a repository that gix does not fully trust, such as one owned by another user that
//!   `safe.directory` does not list, also for a checkout without conversions: git refuses to
//!   work in it, and gix reads only part of its configuration. The trust is the one gix gave the
//!   repository when it was opened, so a caller that opens a repository with full trust whatever
//!   its owner gets no such refusal
//! - without [`Prepare::run_filters()`], a file to write, or with [`Mode::Force`] a touched file
//!   to keep, to which a filter driver applies: a `filter` attribute naming a driver that the
//!   configuration defines (`filter.<name>.*`, in any of its files), whatever gix trusts of it
//! - with it, a `filter.<name>.process`, `smudge` or `clean` without a value, or a
//!   `filter.<name>.required` that is not a boolean git reads as a word or a decimal number, for
//!   a driver that runs
//! - while the driver `lfs` converts files, a checkout that writes or removes `.lfsconfig` so
//!   that `git-lfs` reads other settings from it (line endings aside), a symbolic link as
//!   `.lfsconfig`, and a `.lfsconfig` in another case in the target tree
//! - such a file with a `working-tree-encoding` attribute in any state but unspecified, an
//!   `ident` attribute with a value (which git does not apply and gix does), or an `ident`
//!   attribute where its blob has `$Id:` in it (git replaces expanded forms that gix leaves)
//! - with [`Mode::Force`], a touched file that the target tree has as the index has it, whose
//!   bytes differ from what git writes again for it, such as a file whose conversion the target
//!   tree's `.gitattributes` changes
//! - with `core.symlinks=false`, a symbolic link of the index after the checkout to which a
//!   conversion applies: git writes it as a regular file without conversion, but compares it
//!   with it
//! - a `.gitattributes` that the checkout removes from the worktree, where it writes a file in
//!   its directory or below: git removes it first, gix would still read it
//! - a path of the index after the checkout, or a file to remove, whose name a filesystem may
//!   store as `.gitattributes` (such as `.GITATTRIBUTES`), and a file to write in a directory
//!   that a filesystem may store as one with a `.gitattributes` under another name, whatever
//!   `core.ignoreCase` says
//! - a `core.useNanosec` that is not a boolean, on which git fails
//! - settings that git reads in another way than gix: `core.autocrlf`, `core.safecrlf` or
//!   `core.eol` without a value, or with a value that gix does not read strictly (such as
//!   `bogus`, on which git fails, or `INPUT`), in any file of the configuration
//! - a `.gitattributes` that git reads in another way than gix, among the blobs of the index and
//!   the target tree and the files of the worktree in the root and the directories of the
//!   checkout's paths: one with a line of 2048 bytes or more, of 100 MiB or more, with a NUL,
//!   starting with a byte order mark, defining a macro in quotes (`"[attr]name" ...`), or with an
//!   octal escape of an ASCII character in a pattern in quotes
//! - a global attribute file, or that of Git for Windows, that git reads in another way than gix,
//!   as above, except that git removes the byte order mark of UTF-8 from files; one that cannot be
//!   read is an error, where git warns and goes on without it
//! - a `core.attributesFile` without a value or that cannot be expanded, on which git fails, or
//!   that starts with `%(prefix)/`, as the prefix of git is not known
//! - a checkout that removes, writes or replaces the global attribute file, or a symbolic link that
//!   leads to it, and writes any regular file, since what git does then depends on the order of
//!   the paths; names that differ only in case count as the same. Adding it as a regular file is
//!   supported, and it does not apply to that checkout, as with git
//! - a system attribute file that git may read, but gix does not, or the other way round, if it
//!   assigns attributes other than `diff`, `merge`, `whitespace`, `conflict-marker-size`, `delta`,
//!   `export-ignore`, `export-subst` and `linguist-*` ones, assigns them in another form than
//!   `name=value` or `-name` (a macro of the repository may have their name), or defines a macro:
//!   off Windows, those listed under Conversions; git may have its system file elsewhere
//! - a `GIT_ATTR_NOSYSTEM` that is not a boolean, on which git fails
//! - `attr.tree` in the configuration, or `GIT_ATTR_SOURCE` in the environment of the process,
//!   with which git reads the attributes from a tree, and gix does not
//! - an `info/attributes` file, since gix gives it lower precedence than git does
//! - a `core.sharedRepository` setting other than the default
//! - on Windows without `core.longPaths`, a file to write or remove, or an entry of a directory
//!   to replace, whose absolute path has 248 UTF-16 units or more, where Git for Windows fails
//!
//! # Switching branches
//!
//! [`switch()`] takes the full name of a branch below `refs/heads/`, which must lead to a commit
//! ([`Error::NotABranch`], [`Error::NotACommit`]); [`detach()`] takes a commit, or a tag that
//! leads to one. Before the index is locked, they refuse in both modes:
//!
//! - an operation in progress in the worktree, as git does: `MERGE_HEAD`, `CHERRY_PICK_HEAD`,
//!   `REVERT_HEAD`, `rebase-merge/`, `rebase-apply/` (an am session where it has `applying`) or
//!   `sequencer/todo` ([`Error::OperationInProgress`]). The files are not read, so this refuses
//!   more than git, which lets an unreadable `CHERRY_PICK_HEAD` or `REVERT_HEAD`, a `MERGE_HEAD`
//!   that is a dangling symbolic link, and a `sequencer/todo` that does not start with a pick or a
//!   revert pass. A bisection is no operation in progress.
//! - for [`switch()`], a branch that another worktree uses ([`Error::BranchInUse`]): where its
//!   `HEAD` leads, the branch it rebases (`rebase-merge/head-name`, `rebase-apply/head-name`) or
//!   bisects (`BISECT_START`). The names are compared both as given and after following the
//!   branch's symbolic refs, and `BISECT_START` is read whether or not there is a `BISECT_LOG`,
//!   so this refuses more than git, which compares the name as given and reads `BISECT_START`
//!   only during a bisection. A branch named only with four or more hexadecimal digits is
//!   refused where another worktree's file has an id, which git compares abbreviated. Worktrees
//!   whose directory is gone are included, as with git; the main worktree is left out where
//!   `core.bare` is explicitly true. A branch that the current worktree's `HEAD` already leads
//!   to is checked too, which git skips. A worktree whose `HEAD` is a symbolic link, or leads to
//!   a ref of that worktree (such as below `refs/worktree/`), is refused with
//!   [`Error::Unsupported`]: git reads them in a way that gitperoxide does not.
//!
//! `HEAD` must lead to a commit, or be unborn: one that leads to another object, or through more
//! symbolic refs than git follows, fails with [`Error::Head`], where git switches from an empty
//! tree. So does a branch that `HEAD` leads to whose value changed between the checks and the
//! moment `HEAD` was locked.
//!
//! Then `HEAD` is locked and the checkout runs as for [`tree()`]. Once the index is written, a line
//! is appended to the reflog of `HEAD`, `HEAD` is written, and `MERGE_LABELS`, `MERGE_MSG`,
//! `MERGE_MODE`, `MERGE_RR` and `SQUASH_MSG` are removed, as git does. If the checkout fails,
//! `HEAD` is not changed, where git updates it all the same; if only the reflog or `HEAD` cannot be
//! written, the result is [`Error::HeadNotUpdated`], with the outcome of the checkout. A
//! [`detach()`] at the commit that a detached `HEAD` has already writes neither `HEAD` nor its
//! reflog, but checks out the tree and removes the files above, as git does.
//!
//! The reflog line is written as git writes it, where `core.logAllRefUpdates` asks for one or
//! `logs/HEAD` exists: `checkout: moving from <old> to <new>`, where `<old>` is the short name of
//! the branch `HEAD` led to, the commit of a detached `HEAD`, or `(invalid)`, and `<new>` the short
//! name of the branch or the commit as given; names are written as their bytes, as git writes
//! them, whether they are UTF-8 or not. The reflog of the branch is not written, as `HEAD`
//! refers to it and does not change it. The committer is read as git reads it, from
//! `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL` and `EMAIL` in the environment of the process,
//! whatever permissions the repository was opened with, and from `committer.*` and `user.*` in the
//! configuration; `author.*` is not used for the committer. A name that none of these give is the
//! login name, and an e-mail address `<login name>@<host name>`; git may use the user's full name
//! and look up the host's domain instead. The date is the current time with the
//! local offset, or `GIT_COMMITTER_DATE` in the form `@<seconds> <+hhmm or -hhmm>`.
//!
//! These are refused with [`Error::Unsupported`] before anything changes, where git writes
//! something gitperoxide does not:
//!
//! - a configured committer that is empty or that git would change by removing characters (a name
//!   or e-mail address that is empty, starts or ends with one of `,:;<>"\'` or a byte up to 0x20,
//!   or has `<`, `>` or a newline in it), where a reflog line is to be written
//! - configuration on which git fails as it reads it, whether a reflog line is written or not: a
//!   `user.*`, `author.*` or `committer.*` name or e-mail key without a value, and a value of
//!   `user.useConfigOnly` or `core.logAllRefUpdates` that git does not read
//! - `GIT_COMMITTER_DATE` in any other form, also an empty one
//! - for [`switch()`] from an unborn branch whose reflog exists, which git removes
//! - `AUTO_MERGE`, which git removes as a ref, and `MERGE_AUTOSTASH`, which git applies
//! - a reflog of `HEAD` that is not a regular file, or with a parent that is not a directory
//!
//! A `HEAD.lock` that exists fails the switch with [`Error::Head`] before anything changes; git
//! checks out the tree first.
//!
//! # Restoring files
//!
//! [`restore()`] writes the files that its patterns select as the index has them. Local changes to
//! them are lost, without a question. [`Restore::source()`] and [`Restore::staged()`] choose what
//! to restore from, and whether the index is restored, too:
//!
//! | `source` | `staged` | restores from | changes | like |
//! |---|---|---|---|---|
//! | none | `false` | the index | the worktree | `git restore` |
//! | none | `true` | `HEAD` | the index and the worktree | `git restore -SW` |
//! | a tree | `false` | the tree | the worktree | `git restore -s <tree>` |
//! | a tree | `true` | the tree | the index and the worktree | `git restore -s <tree> -SW` |
//!
//! `HEAD`, its branch and an operation in progress stay as they are. The patterns select among the
//! paths of the index and of the tree, and each has to match one ([`Error::Pattern`]). Entries
//! marked skip-worktree are passed over, as with git, and do not count as a match; those marked
//! assume-unchanged are restored. A file that is not tracked is left alone, unless the tree has its
//! path or it is in a directory that is replaced (see below): then it is lost, as with git.
//!
//! - A file that the tree or index has is written, unless it is unchanged. As with git, one that
//!   was only touched is written again. A directory at its path is replaced with everything in it,
//!   unless a repository is in it.
//! - A file that the tree does not have is removed, along with directories that become empty. A
//!   directory at its path stays and is reported in [`Outcome::not_removed`].
//! - An unmerged path is restored from a tree that has it. Otherwise it is refused with
//!   [`Error::UnmergedPath`]. Conflicts at other paths stay.
//! - Submodules are not entered: a missing directory is created, and one that is there stays.
//!
//! Without a `source`, or with `staged`, the index is written if an entry changes, and restored
//! files get their new metadata there. If a file cannot be written, the index stays as it was,
//! where git writes it, and the same restore can be run again.
//!
//! Files are converted with the attributes that git finds after the restore: those of the
//! `.gitattributes` files in the worktree, including the ones that are restored, and where the
//! worktree has none, those of the index. So `git status` does not show a file as changed that was
//! restored with the index. One that was unchanged with the attributes from before is not written
//! again, as with git, and may be shown if the new ones convert it in another way.
//!
//! These differ from git:
//!
//! - Where `.gitattributes` files are restored, too, git may convert files with the attributes from
//!   before: those that it read to compare an earlier file of the index or the attribute file
//!   itself, or those of the index that is about to lose them.
//! - A pattern selects every path that it matches. Once a pattern without wildcards is a whole
//!   path, git does not look for others with it: with `:(icase)foo`, it may restore `Foo` and leave
//!   `foo` as it is.
//! - No driver runs to find out whether a file changed. If its metadata does not tell and a filter
//!   driver applies to it, it is written again. Git runs `clean` and may keep it.
//! - Where the filesystem ignores case and a file was renamed only in case, restoring the old name
//!   keeps the file. Git writes it and then removes it under the new name.
//! - Conflicts that were resolved can no longer be brought back with `git checkout -m` once the
//!   index is written; see [the index file](mod@crate::index#the-index-file).
//!
//! These are refused with [`Error::Unsupported`] before anything is changed:
//!
//! - a file from the index that was added with intent-to-add, which git empties
//! - something other than a directory at a parent of a file to write, which git removes, unless it
//!   is a file that is removed by the same restore
//! - an entry marked skip-worktree for which the tree has other content, which git writes
//! - a tree with a file where the index has a directory, or the other way round, if an entry has to
//!   go that is not selected, which git drops
//! - a file to write whose name differs only in case or Unicode composition from another entry's,
//!   if the worktree has one file for both, and one to remove if the other entry is not selected;
//!   git overwrites or removes the file of the other entry
//! - a `.gitattributes` file that a filter driver converts, and a file to write or remove that is
//!   the global attribute file or leads to it, also where it is new
//! - what a checkout with [`Mode::Force`] refuses for the paths concerned (see [What is not
//!   supported](#what-is-not-supported), [Submodules](#submodules) and [Filter
//!   drivers](#filter-drivers)), except that these are restored: touched files whose bytes change,
//!   files below a `.gitattributes` that is removed, entries added with intent-to-add for which the
//!   tree has an empty file, and paths to remove with something other than a file at them.
//!   Attribute files are checked before they are restored, so one that is refused in the worktree
//!   has to be removed first.
//!
//! # How the checkout proceeds
//!
//! Hooks are looked for first, after a check of the repository's configuration, unless they are
//! skipped. For [`switch()`] and [`detach()`], this comes after the checks of [Switching
//! branches](#switching-branches) and before `HEAD` is locked. Then the index is locked, and is
//! kept locked until it is written. With the lock held, the index and `HEAD` are read again, and
//! the checks run in this order: the repository's configuration, its trust and the system and
//! global attribute files; with Safe, unmerged entries; the entries of `HEAD`, the index and the
//! target tree; `.gitattributes` files and links; the worktree, path by path, where unsupported
//! states come before local changes; the index after the checkout and the conversions of the files
//! to write; and, on Windows, the length of the paths to write and remove. Then the files of
//! removed paths are removed, along with directories that become empty, directories in the way of
//! files are replaced, in the order of the index, and new and changed files are written. Files
//! that do not change are not touched. Finally the index is written: entries that are kept keep
//! their file metadata and marks (refreshed where the file is unchanged), entries taken from the
//! target tree get the metadata of the written file (of a symbolic link itself, not of its
//! target).
//! Kept entries keep their mode, also where the file's executable bit differs with
//! `core.fileMode=false`.
//!
//! The index is written in version 2 (or 3, if an entry needs it) and without extensions. Git
//! recreates them when it needs them, except for the one with which `git checkout -m` brings back
//! resolved conflicts.
//!
//! A file that cannot be removed does not fail the checkout: it remains in the worktree as an
//! untracked file and is reported in [`Outcome::not_removed`], as git does, and so does the
//! directory of a submodule that is not empty. A file that cannot be
//! written fails the checkout with [`Error::Write`] once all other files were handled, and the
//! index is not written, as git does. A directory in the way of a file that cannot be emptied
//! fails it at once, before any file is written; git stops there too, after writing the files
//! that come before it.

pub(crate) mod convert;
mod decision;
pub(crate) mod engine;
mod error;
pub(crate) mod filter;
pub(crate) mod global_attributes;
mod restore;
mod switch;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::BString;

pub use error::{Error, FilterError, LocalChange, LocalChangeKind, Operation, PathError};
pub use restore::{Restore, restore};

/// How to treat local changes. Without local changes, both modes give the same result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Keep local changes, and refuse the checkout with [`Error::LocalChanges`] if it would lose
    /// them, like `git read-tree -m -u <HEAD> <tree>`, or `git switch` for [`switch()`] and
    /// [`detach()`].
    Safe,
    /// Discard local changes, like `git read-tree --reset -u <tree>`, or `git switch --force`
    /// for [`switch()`] and [`detach()`]. Untracked files are kept, except where they are in the
    /// way of the target tree's files.
    Force,
}

/// The result of a checkout.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Outcome {
    /// The number of files of removed paths that were removed from the worktree, counting the
    /// empty directories of removed submodules. Entries of directories replaced by files are not
    /// counted.
    pub files_removed: usize,
    /// The number of files written to the worktree, counting the directories created for
    /// submodules. A submodule whose directory was there already is not counted.
    pub files_written: usize,
    /// The files that could not be removed, and the directories of removed submodules that could
    /// not be removed: a checked-out submodule is one, whose error is
    /// [`std::io::ErrorKind::DirectoryNotEmpty`], and a file or symbolic link at a submodule's
    /// path another ([`std::io::ErrorKind::NotADirectory`]). They remain in the worktree, and the
    /// index no longer tracks them. A submodule's directory in a directory that the target tree
    /// replaces by a file is listed too, and then removed with that directory, as git does.
    pub not_removed: Vec<PathError>,
    /// The files to which a filter driver that is not required applies, and whose driver failed
    /// ([`Prepare::run_filters()`]). They were written without its conversion, as git writes
    /// them; the error of each wraps a [`FilterError`].
    pub unfiltered: Vec<PathError>,
}

/// Prepare checking out `tree_ish` into the worktree of `repo`.
///
/// `tree_ish` may be a tree, or a commit or tag that leads to one.
pub fn tree(repo: &gix::Repository, tree_ish: impl Into<gix::ObjectId>, mode: Mode) -> Prepare<'_> {
    Prepare {
        repo,
        target: Target::Tree(tree_ish.into()),
        mode,
        run_filters: false,
        skip_hooks: false,
    }
}

/// Prepare switching the worktree of `repo` to `branch`, like `git switch <branch>`: check out the
/// tree of the branch's commit, then make `HEAD` refer to the branch.
///
/// `branch` is the full name of a branch, such as `refs/heads/main`. A symbolic ref below
/// `refs/heads/` is accepted if it leads to a commit; `HEAD` then refers to it, not to where it
/// leads, as with git. See the [module documentation](self) for what is checked and written.
pub fn switch<'repo>(
    repo: &'repo gix::Repository,
    branch: &gix::refs::FullNameRef,
    mode: Mode,
) -> Prepare<'repo> {
    Prepare {
        repo,
        target: Target::Branch(branch.to_owned()),
        mode,
        run_filters: false,
        skip_hooks: false,
    }
}

/// Prepare detaching `HEAD` of `repo` at `commit`, like `git switch --detach <commit>`: check out
/// the commit's tree, then set `HEAD` to the commit.
///
/// `commit` may be a commit, or a tag that leads to one; `HEAD` is set to the commit. See the
/// [module documentation](self) for what is checked and written.
pub fn detach(repo: &gix::Repository, commit: impl Into<gix::ObjectId>, mode: Mode) -> Prepare<'_> {
    Prepare {
        repo,
        target: Target::Detach(commit.into()),
        mode,
        run_filters: false,
        skip_hooks: false,
    }
}

/// A checkout that is ready to run with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    target: Target,
    mode: Mode,
    run_filters: bool,
    skip_hooks: bool,
}

/// What a [`Prepare`] checks out.
enum Target {
    Tree(gix::ObjectId),
    Branch(gix::refs::FullName),
    Detach(gix::ObjectId),
}

impl Prepare<'_> {
    /// Run the filter drivers that the configuration defines (`filter.<driver>.*`) for the files
    /// they apply to, as git runs them, instead of failing with [`Error::Unsupported`]. See the
    /// [module documentation](self#filter-drivers) for what this allows and what it does not.
    pub fn run_filters(mut self, run: bool) -> Self {
        self.run_filters = run;
        self
    }

    /// Go on without running the hooks git would run, instead of failing with
    /// [`Error::Unsupported`] if there are any. See the [module documentation](self#hooks).
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Check out the tree into the index and the worktree, and for [`switch()`] and [`detach()`]
    /// update `HEAD`.
    ///
    /// `should_interrupt` is checked until the first file is changed; once that happened, the
    /// checkout runs to the end.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Error> {
        let Prepare {
            repo,
            target,
            mode,
            run_filters,
            skip_hooks,
        } = self;
        crate::git_config::check_storage(repo.config_snapshot().plumbing())
            .map_err(Error::Unsupported)?;
        match target {
            Target::Tree(tree_ish) => {
                let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
                let target_tree = peel_to_tree(repo, tree_ish)?;
                if !skip_hooks {
                    check_hooks(repo, &["post-index-change"])?;
                }
                // As `git read-tree -u`, which sends a process only the blob.
                let filters = engine::Filters {
                    run: run_filters,
                    metadata: Default::default(),
                };
                run_engine(
                    repo,
                    &workdir,
                    Start::Head,
                    target_tree,
                    (mode, filters),
                    progress,
                    should_interrupt,
                )
            }
            Target::Branch(branch) => switch::run(
                repo,
                switch::Goal::Branch(branch),
                (mode, run_filters),
                skip_hooks,
                progress,
                should_interrupt,
            ),
            Target::Detach(commit) => switch::run(
                repo,
                switch::Goal::Detach(commit),
                (mode, run_filters),
                skip_hooks,
                progress,
                should_interrupt,
            ),
        }
    }
}

/// Refuse the hooks git would run for `events`. What the repository's configuration refuses
/// whatever the hooks comes first, so that a caller does not skip them in vain.
fn check_hooks(repo: &gix::Repository, events: &[&str]) -> Result<(), Error> {
    engine::check_repository(repo)?;
    crate::hooks::refuse(repo, events).map_err(Error::Unsupported)
}

/// Check out the tree of `commit` into the new repository `repo`, which has no index. Files that
/// are there are not overwritten. `submodule.recurse` is not read, as git's clone does not.
///
/// With `run_filters`, filter drivers run, and a filter process gets `ref_name` (the branch
/// `HEAD` refers to, none if it is detached) and the commit, as `git clone` sends them.
pub(crate) fn fresh(
    repo: &gix::Repository,
    commit: gix::ObjectId,
    (run_filters, ref_name): (bool, Option<&gix::refs::FullNameRef>),
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
    let filters = engine::Filters {
        run: run_filters,
        metadata: filter::Metadata {
            ref_name: ref_name.map(|name| name.as_bstr().to_owned()),
            treeish: Some(commit),
        },
    };
    run_engine(
        repo,
        &workdir,
        Start::Nothing,
        peel_to_tree(repo, commit)?,
        (Mode::Safe, filters),
        progress,
        should_interrupt,
    )
}

pub(crate) use switch::{
    BRANCH_STATE, Head, check_operations, commit_and_tree, exists, head_tree as tree_of_head,
    read_head,
};

/// Refuse what the engine refuses whatever the target tree is, before anything is changed or
/// fetched: the repository's configuration, a sparse index, unmerged entries with [`Mode::Safe`],
/// entries the checkout does not handle, and submodules with `submodule.recurse`, in the index
/// and `head_tree`. The engine checks all of it again once the index is locked.
pub(crate) fn check_before(
    repo: &gix::Repository,
    head_tree: gix::ObjectId,
    mode: Mode,
) -> Result<(), Error> {
    let index = read_index(repo)?;
    let head = repo
        .index_from_tree(&head_tree)
        .map_err(Error::boxed(Error::Objects))?;
    engine::check_before(repo, &index, &head, mode)
}

/// Check out `target_tree` over `head_tree`, without changing `HEAD`, as git's merge and reset do
/// it: a filter process gets the ref and the commit `for_filters`.
pub(crate) fn commit_over(
    repo: &gix::Repository,
    head_tree: gix::ObjectId,
    target_tree: gix::ObjectId,
    for_filters: (Option<&gix::bstr::BStr>, Option<gix::ObjectId>),
    (mode, run_filters): (Mode, bool),
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
    let filters = engine::Filters {
        run: run_filters,
        metadata: filter::Metadata {
            ref_name: for_filters.0.map(ToOwned::to_owned),
            treeish: for_filters.1,
        },
    };
    run_engine(
        repo,
        &workdir,
        Start::Tree(head_tree),
        target_tree,
        (mode, filters),
        progress,
        should_interrupt,
    )
}

/// Why [`merged()`] failed.
pub(crate) enum MergedError {
    /// The index has other entries than `HEAD` at these paths. Nothing was changed.
    Staged(Vec<BString>),
    Checkout(Error),
}

impl From<Error> for MergedError {
    fn from(err: Error) -> Self {
        MergedError::Checkout(err)
    }
}

/// Check out `merged_tree`, the result of a merge into `head_tree`, without changing `HEAD`. As
/// git's merge, this keeps changes in the worktree, and refuses any in the index. A filter process
/// gets neither a ref nor a commit.
pub(crate) fn merged(
    repo: &gix::Repository,
    head_tree: gix::ObjectId,
    merged_tree: gix::ObjectId,
    run_filters: bool,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, MergedError> {
    let workdir = repo.workdir().ok_or(Error::NoWorktree)?.to_owned();
    let filters = engine::Filters {
        run: run_filters,
        metadata: Default::default(),
    };
    run_engine_if(
        repo,
        &workdir,
        Start::Tree(head_tree),
        merged_tree,
        (Mode::Safe, filters),
        |index, head| match staged(index, head) {
            paths if paths.is_empty() => Ok(()),
            paths => Err(MergedError::Staged(paths)),
        },
        progress,
        should_interrupt,
    )
}

/// The paths at which `index` has another entry than `head`, the index of the tree of `HEAD`, among
/// them those added with intent-to-add. Empty if there are unmerged entries, which are refused as
/// such.
pub(crate) fn staged(index: &gix::index::State, head: &gix::index::State) -> Vec<BString> {
    use gix::index::entry::Flags;

    if index.entries().iter().any(|entry| entry.stage_raw() != 0) {
        return Vec::new();
    }
    let entries = |state: &'_ gix::index::State| -> BTreeMap<BString, _> {
        state
            .entries()
            .iter()
            .map(|entry| {
                let is_intent = entry.flags.contains(Flags::INTENT_TO_ADD);
                (
                    entry.path(state).to_owned(),
                    (entry.mode, entry.id, is_intent),
                )
            })
            .collect()
    };
    let (mut ours, head) = (entries(index), entries(head));
    let mut paths: Vec<BString> = Vec::new();
    for (path, entry) in head {
        if ours.remove(&path) != Some(entry) {
            paths.push(path);
        }
    }
    paths.extend(ours.into_keys());
    paths.sort();
    paths
}

/// What the index and the worktree are taken to have before a checkout.
enum Start {
    /// The tree of `HEAD`, as it is once the index is locked.
    Head,
    Tree(gix::ObjectId),
    /// Nothing, in a new repository.
    Nothing,
}

/// Check out `target_tree` into the index and the worktree with the engine.
fn run_engine(
    repo: &gix::Repository,
    workdir: &Path,
    start: Start,
    target_tree: gix::ObjectId,
    (mode, filters): (Mode, engine::Filters),
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, Error> {
    run_engine_if(
        repo,
        workdir,
        start,
        target_tree,
        (mode, filters),
        |_, _| Ok(()),
        progress,
        should_interrupt,
    )
}

/// As [`run_engine()`], if `check` allows it for the index and that of the tree of `HEAD`, which
/// it gets once the index is locked.
#[expect(clippy::too_many_arguments)]
fn run_engine_if<E: From<Error>>(
    repo: &gix::Repository,
    workdir: &Path,
    start: Start,
    target_tree: gix::ObjectId,
    (mode, filters): (Mode, engine::Filters),
    check: impl FnOnce(&gix::index::State, &gix::index::State) -> Result<(), E>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Outcome, E> {
    let lock = lock_index(repo)?;

    // With the lock held, read the index and HEAD again: they may have changed since `repo`
    // was opened, and nobody else can change the index until it is written.
    let index = read_index(repo)?;
    let is_clone = matches!(start, Start::Nothing);
    let head_tree = match start {
        Start::Head => head_tree(repo)?,
        Start::Tree(tree) => tree,
        Start::Nothing => gix::ObjectId::empty_tree(repo.object_hash()),
    };
    let head = repo
        .index_from_tree(&head_tree)
        .map_err(Error::boxed(Error::Objects))?;
    check(&index, &head)?;
    let target = index_of_tree(repo, target_tree)?;

    Ok(engine::update(
        engine::Update {
            repo,
            workdir,
            lock,
            index,
            rule: match mode {
                Mode::Safe => engine::Rule::TwoWayMerge { head: head.into() },
                Mode::Force => engine::Rule::Reset { head: head.into() },
            },
            target,
            is_clone,
            filters,
        },
        progress,
        should_interrupt,
    )?)
}

/// The index that has what `tree` has, if git allows its names in an index.
pub(crate) fn index_of_tree(
    repo: &gix::Repository,
    tree: gix::ObjectId,
) -> Result<gix::index::State, Error> {
    let index = entries_of_tree(repo, tree)?;
    check_symlinked_gitmodules(&index)?;
    Ok(index)
}

/// Like [`index_of_tree()`], leaving [`check_symlinked_gitmodules()`] to the caller.
fn entries_of_tree(
    repo: &gix::Repository,
    tree: gix::ObjectId,
) -> Result<gix::index::State, Error> {
    match repo.index_from_tree(&tree) {
        Ok(index) => Ok(index.into()),
        Err(err) if err.is_validation() => Err(Error::InvalidPath(err.into())),
        Err(err) => Err(Error::Objects(err.into())),
    }
}

/// Refuse a symbolic link of the target tree whose name a filesystem may take for `.gitmodules`,
/// as git does. gix validates the names of the target tree without their mode, which leaves out
/// this check of git's.
///
/// The protections for HFS+ and NTFS are applied whatever `core.protectHFS` and
/// `core.protectNTFS` say, since the repository's settings are not available here; this refuses
/// more names than git does on some platforms.
fn check_symlinked_gitmodules(target: &gix::index::State) -> Result<(), Error> {
    use gix::bstr::ByteSlice;
    use gix::validate::path::component;

    let options = component::Options {
        protect_windows: false,
        protect_hfs: true,
        protect_ntfs: true,
    };
    for entry in target.entries() {
        if entry.mode != gix::index::entry::Mode::SYMLINK {
            continue;
        }
        let path = entry.path(target);
        let name = path.rsplit_str("/").next().unwrap_or_default().as_bstr();
        if let Err(err @ component::Error::SymlinkedGitModules) =
            gix::validate::path::component(name, Some(component::Mode::Symlink), options)
        {
            return Err(Error::InvalidPath(format!("'{path}': {err}").into()));
        }
    }
    Ok(())
}

pub(crate) fn peel_to_tree(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<gix::ObjectId, Error> {
    let object = match repo.find_object(id) {
        Ok(object) => object,
        Err(err) if err.is_not_found() => return Err(Error::NotATree(id)),
        Err(err) => return Err(Error::Objects(err.into())),
    };
    match object.peel_to_tree() {
        Ok(tree) => Ok(tree.id),
        Err(err) if err.is_not_found() => Err(Error::Objects(err.into())),
        Err(_) => Err(Error::NotATree(id)),
    }
}

/// Lock the index until the lock is committed or dropped.
pub(crate) fn lock_index(repo: &gix::Repository) -> Result<gix::lock::File, Error> {
    gix::lock::File::acquire_to_update_resource(
        repo.index_path(),
        gix::lock::acquire::Fail::Immediately,
        None,
        // `core.sharedRepository` other than the default is refused before anything is
        // written, so the lock gets the permissions of the default policy.
        Default::default(),
    )
    .map_err(|err| {
        if err.is_retryable() {
            Error::Locked
        } else {
            Error::Lock(err.into())
        }
    })
}

/// Read the index from disk, or start from an empty one if there is no index file.
pub(crate) fn read_index(repo: &gix::Repository) -> Result<gix::index::State, Error> {
    match std::fs::symlink_metadata(repo.index_path()) {
        Ok(_) => Ok(repo
            .open_index()
            .map_err(Error::boxed(Error::Index))?
            .into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(gix::index::State::new(repo.object_hash()))
        }
        Err(err) => Err(Error::Index(err.into())),
    }
}

/// The tree of `HEAD`, or the empty tree if `HEAD` is unborn.
pub(crate) fn head_tree(repo: &gix::Repository) -> Result<gix::ObjectId, Error> {
    let mut head = repo.head().map_err(Error::boxed(Error::Head))?;
    if head.is_unborn() {
        return Ok(gix::ObjectId::empty_tree(repo.object_hash()));
    }
    let commit = head.peel_to_commit().map_err(Error::boxed(Error::Head))?;
    commit
        .tree_id()
        .map(|id| id.detach())
        .map_err(Error::boxed(Error::Head))
}
