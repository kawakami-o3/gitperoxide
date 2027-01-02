# gitperoxide

A pure-Rust library built on [gitoxide](https://github.com/GitoxideLabs/gitoxide) (gix) that provides:

- push (a receive-pack client over HTTP(S))
- fetch (over HTTP(S), with what git does around it: tags, pruning, `FETCH_HEAD`, reflogs)
- clone (over HTTP(S), as one operation that leaves nothing behind if it fails)
- checkout into an existing worktree (switch / detach)
- pull (fast-forward only)
- merge (of one commit into the current branch, where nothing conflicts)
- reset (soft, mixed and hard), unstaging and restoring files
- index updates by path (add / remove, or `git rm` with the file) or pattern (`git add --all`,
  `git add --update`), and trees written from the index

## Crates

| Crate | Purpose |
|---|---|
| `gitperoxide` | The library |
| `gitperoxide-testsuite` | Behaviour test suite using the git CLI as the reference (not published) |
| `gitperoxide-libgit2-compare` | Records differences from libgit2's checkout (not published) |

## Pushing

`push::prepare(&repo, name)` pushes to a configured remote, and `push::prepare_url(&repo, url)`
to a URL:

```rust,ignore
let result = gitperoxide::push::prepare(&repo, "origin".into())
    .with_credentials(credentials)
    .update(update)
    .execute(&mut progress, &should_interrupt);
```

Like git, a push to a remote goes to each of its push URLs in turn, and the result has one
`Destination` per URL with the status of every update. `execute()` returns `Outcome` if the push
failed for none of the URLs; updates that a remote refused are reported there. Otherwise it
returns `Failure`, which also tells what was pushed to the other URLs and which were not tried.

Like git since 2.56, a push to a URL also updates the remote-tracking refs of the remote that
pushes there, if there is exactly one. The documentation of the `push` module lists the settings
that are read and those with which a push is refused.

URL-scoped settings are matched as git matches them: `http.<url>.extraHeader`,
`http.<url>.followRedirects` and `credential.<url>.*` (helpers, `username`, `useHttpPath`) apply
to the URLs git applies them to, for pushes, fetches and clones alike.

A push is refused if git would run a `pre-push` or `reference-transaction` hook, since
gitperoxide does not run them; `skip_hooks(true)` pushes without them. A push that git would sign
(`push.gpgSign`) is refused too. In a repository with Git LFS, the `pre-push` hook sends the
content of the LFS files: run `git lfs push <remote> <ref>` first, and push only if it succeeded.

## Fetching

`fetch::prepare(&repo, name)` fetches from a configured remote what its fetch refspecs say:

```rust,ignore
let outcome = gitperoxide::fetch::prepare(&repo, "origin".into())
    .with_credentials(credentials)
    .execute(&mut progress, &should_interrupt)?;
```

`refspecs(["main", "+refs/heads/*:refs/x/*"])` fetches what these say instead. The
remote-tracking refs of what is fetched are updated too. `fetch::prepare_url(&repo, url)` fetches
from a URL that need not be configured. `depth(Depth::Commits(n))` limits the history, and
`Depth::Deepen(n)` and `Depth::Full` extend it again. See `Depth` for how the remote counts.

`execute()` fails without having changed a ref, or returns an `Outcome` with the status of every
ref. One that was not updated does not stop the others, so look at `Outcome::is_complete()`. Every
fetch that receives something adds a pack, and no maintenance is started. The documentation of the
`fetch` module lists the settings that are followed, those with which a fetch is refused, and the
differences from git.

## Cloning

`clone::prepare(url, directory)` makes a repository with a worktree, without `git`:

```rust,ignore
let outcome = gitperoxide::clone::prepare(url, directory)
    .with_credentials(credentials)
    .execute(&mut progress, &should_interrupt)?;
let repo = outcome.repository;
```

If it fails or is interrupted, what it made is removed, and an empty directory that was there stays.
Only if everything was received and the files cannot be checked out (`Error::Checkout`) is the
repository kept. The documentation of the `clone` module says how to go on from there, for example
for repositories that use Git LFS, and lists the settings that are followed and the differences
from git.

## Pulling

`pull::fast_forward(&repo, mode)` fetches the upstream of the current branch and moves the
branch, the index and the worktree forward to it, like `git pull --ff-only`:

```rust,ignore
let outcome = gitperoxide::pull::fast_forward(&repo, gitperoxide::pull::Mode::Safe)
    .with_credentials(credentials)
    .execute(&mut progress, &should_interrupt)?;
```

With `Mode::Safe`, local changes are kept, and the pull is refused where they would be lost. With
`Mode::Force`, they are discarded, like `git reset --hard` after the fetch. Histories that
diverged are refused in both modes. What can be refused without the fetched commit is refused
before anything is fetched. The documentation of the `pull` module lists what is fetched and
written, the settings with which a pull is refused, and the differences from git.

## Merging

`merge::prepare(&repo, theirs)` merges a branch, a tag or a commit into the current branch, like
`git merge --no-edit`: `HEAD` is moved forward if it can be, and a merge commit is made otherwise:

```rust,ignore
use gitperoxide::merge::{self, Error};

match merge::prepare(&repo, "side").execute(&mut progress, &should_interrupt) {
    Ok(outcome) => println!("{:?}", outcome.merge),
    Err(Error::Conflicts { paths, .. }) => println!("conflicts in {paths:?}"),
    Err(err) => return Err(err.into()),
}
```

If the merge conflicts, nothing is changed. Local changes are kept, and the merge is refused where
they would be lost. Where git may merge in another way than gix, such as with several renamed files
that are similar to each other, the merge is refused, too. The documentation of the `merge` module
lists what is refused, what is written, and the differences from git.

## Resetting

`reset::soft(&repo, target)`, `reset::mixed()` and `reset::hard()` move the current branch to a
commit, like `git reset`. `mixed()` also resets the index, and `hard()` the index and the worktree:

```rust,ignore
use gitperoxide::reset::{self, Target};

let outcome = reset::hard(&repo, Target::Head).execute(&mut progress, &should_interrupt)?;
```

`Target::Head` stays at the current commit and discards changes. The state of a merge, cherry-pick
or revert in progress is removed, as with git. The documentation of the `reset` module lists what
is written, what is refused, and the differences from git.

## Restoring files

`checkout::restore()` takes the files that patterns select back to what the index has, like
`git restore`. Local changes to them are lost. `source()` restores from a tree or commit instead,
and `staged(true)` restores the index, too:

```rust,ignore
use gitperoxide::checkout;

checkout::restore(&repo, ["src"]).execute(&mut progress, &should_interrupt)?;
checkout::restore(&repo, ["."])
    .source(commit)
    .staged(true)
    .execute(&mut progress, &should_interrupt)?;
```

`unstage()` of an [index update](#updating-the-index) takes staged changes back and leaves the files
alone. The documentation of the `checkout` module lists what is refused and the differences from
git.

## Updating the index

`index::update(&repo)` adds files to the index and removes entries, like `git add <file>` and
`git rm --cached <file>`, and `index::write_tree()` writes the tree of an index, like
`git write-tree`:

```rust,ignore
use gitperoxide::index;

let outcome = index::update(&repo)
    .add("src/main.rs")
    .remove("src/old.rs")
    .execute(&mut progress, &should_interrupt)?;
let tree = index::write_tree(&repo, &index::read(&repo)?)?;
```

`add_all()` and `update_tracked()` take patterns, like `git add --all` and `git add --update`, and
make the index follow the worktree, with what was deleted:

```rust,ignore
index::update(&repo)
    .add_all(["src", ":!src/generated"])
    .execute(&mut progress, &should_interrupt)?;
```

`unstage()` makes the index have what `HEAD` has at the selected paths, like
`git reset -- <paths>`, and `reset_to()` what another tree has:

```rust,ignore
index::update(&repo)
    .unstage(["src"])
    .execute(&mut progress, &should_interrupt)?;
```

`remove()` leaves the file alone, and `remove_file()` deletes it, unless changes would be lost.

All operations are applied, or the index stays as it was. Files are converted as git converts them,
with filter drivers only if `run_filters(true)` allows them. Where git would do something else than
what was asked for without an error, such as leaving a file alone that is marked assume-unchanged,
the update fails. The documentation of the `index` module lists these cases and what is not
supported.

## TLS

No TLS implementation is enabled by default; choose one to push, fetch or clone over https:

| Feature | TLS |
|---|---|
| `rustls` | rustls with the aws-lc-rs crypto provider and the platform's certificate verifier |
| `native-tls` | The platform's TLS library |
| `rustls-no-provider` | rustls with the crypto provider that the application installs |

With `rustls-no-provider`, install the provider (such as ring's) with `install_default()` before
pushing, fetching or cloning.

With any of these features, git's settings for certificates are followed: `http.sslCAInfo`,
`http.sslCAPath`, `http.sslVerify`, `http.sslCert`, `http.sslKey` and `http.sslVersion`, also per
URL, and the variables such as `GIT_SSL_CAINFO` and `GIT_SSL_NO_VERIFY`. Without one, they are
refused.

**An application that trusts only certificates of its own choice must call
`skip_tls_settings(true)`**, as the settings of the user may otherwise add others or turn the
verification off. The documentation of the `push` module lists what is followed and what is refused.

## Proxies

The proxy is the one that git would use: that of `remote.<name>.proxy`, `http.proxy` or the
variables `https_proxy`, `http_proxy` and `all_proxy`, less the hosts of `no_proxy`. To choose
another one in the application, see the documentation of the `push` module. With
`skip_proxy_settings(true)`, the HTTP client chooses by itself.

## Conversions on checkout

Checkout writes files with the line-ending and `ident` conversions of git (`text`, `eol`,
`crlf`, `core.autocrlf`, `core.eol`), and runs no external program unless the caller allows
filter drivers with `run_filters(true)`. Then the drivers of the configuration, Git LFS among
them, run as git runs them, all before the first change: a required driver that fails, and an
interrupt, leave the worktree and the index as they were, and a driver that does not answer is
stopped when the checkout is interrupted. Without it, files to which a filter driver of the
configuration applies are refused with `Error::Unsupported`, as are `working-tree-encoding`
and a few settings and attribute files that git reads in another way than gix, before anything
is changed; the documentation of the `checkout` module lists them. So is a
repository that gix does not fully trust, such as one owned by another user that
`safe.directory` does not list, also for checkouts without conversions; a caller that opens a
repository with full trust whatever its owner bypasses that refusal.

A checkout is refused if git would run a `post-index-change` hook, and `switch` and `detach` also
for a `post-checkout` or `reference-transaction` hook, since gitperoxide does not run them;
`skip_hooks(true)` checks out without them. Git LFS installs a `post-checkout` hook, which only
makes files with the `lockable` attribute read-only.

The conversion settings come from the configuration that the repository was opened with.
Repositories opened with gix's default options read the system-wide git configuration. On
Windows, gix finds it by asking the installed git, so on a machine with Git for Windows it reads
that installation's `etc/gitconfig`, which may set `core.autocrlf=true`; checkout then converts
line endings as git does. On a machine without git it reads none. Where Git LFS is installed,
that configuration may define the `filter.lfs` driver, and checkouts of repositories whose
`.gitattributes` apply `filter=lfs` to the files they write run it or are refused, as
`run_filters` says. Without a `filter.lfs` driver, LFS pointer files are written as they are,
as git does. Repositories opened with
isolated options read neither the system nor the global configuration, nor includes and
configuration from the environment.

The global attribute file (`core.attributesFile`, or `git/attributes` in the configuration directory
of the user) applies as with git. So does the `etc/gitattributes` of Git for Windows, where gix
reads it: not with isolated options, nor with `GIT_ATTR_NOSYSTEM` set. On other systems, where the
system attribute file is depends on how git was installed, which gitperoxide does not find out: a
file in one of the usual places is accepted as long as it assigns only attributes that do not change
what is written, such as `diff=astextplain`. The test `configuration_of_git_for_windows_is_accepted`
prints the file that Git for Windows installs.

## Acknowledgements

gitperoxide depends on gitoxide for everything else: repository access, the object database, transports, receiving packs and more.
Thanks to the gitoxide maintainers and contributors.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
