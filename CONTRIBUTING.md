# Contributing

## Checks before a pull request

The tests run on the author's machine, not in CI: Actions minutes are limited for this
repository. Before opening a pull request, and again after merging `main` into its branch, run

```sh
git fetch origin
scripts/check.sh --strict
```

and paste the summary it prints at the end into the pull request. The summary names the commit
that was checked, whether the tree had uncommitted or untracked files, and how far it is behind
`origin/main`, so that a reviewer can tell what the results stand for.

New lints of clippy come with a new stable Rust, so run `rustup update` before the checks.

`scripts/check.sh` runs these stages, each with a log in `target/check/<stage>.log`:

- `fmt`, `clippy`, `doc`, `features`: formatting, lints, documentation and the TLS features.
- `msrv`: the workspace with the minimum supported Rust version, from `rust-version` in
  `Cargo.toml`.
- `windows`: clippy for Windows, of the whole workspace with the test suite's C dependencies
  (macOS only). Without the Windows SDK, only the library is linted.
- `test`: the workspace tests on this machine.
- `linux`: the workspace tests in Docker on Linux, as a user other than root, with the files on
  a case-sensitive file system.

Stages can be named to run only those (`scripts/check.sh fmt clippy`), and `--quick` leaves out
the two test stages. A stage whose tools are missing is skipped and shown so in the summary;
`--strict` counts it as a failure, and uncommitted or untracked files too.

## What CI runs

Nothing runs on its own: pull requests, pushes and schedules start no workflow, since Actions
minutes are limited for this repository. Both workflows are started by hand (Actions, the
workflow, Run workflow):

- `CI`: the tests on Windows or on Linux. Windows cannot be tested locally; Linux on CI runs on
  x86_64 with two CPUs, where failures that depend on timing may show that a local run does
  not. Run them only for changes that need it, and narrow them with `test_args`, such as
  `-p gitperoxide-testsuite --test clone`, which builds and runs that test binary only. On
  Windows, the whole workspace can take more than two hours, and a run costs about twenty times
  as much as one on Linux.
- `gix main`: the tests against gitoxide's main branch, before following a new gix release.

## Setting up

- Rust through rustup, with the minimum supported version and the Windows target:

  ```sh
  rustup toolchain install 1.95
  rustup target add x86_64-pc-windows-msvc
  ```

- git of the version that the tests compare against, `GIT_VERSION` in
  `.github/actions/install-git/action.yml`. A package manager's git does as long as it has that
  version. Otherwise build it as that action does, checking the tarball against
  `GIT_SOURCE_SHA256` there, and point `CHECK_GIT_DIR` at the directory with its `git`:

  ```sh
  curl -fsSLO https://cdn.kernel.org/pub/software/scm/git/git-2.56.1.tar.xz
  shasum -a 256 git-2.56.1.tar.xz
  tar -xJf git-2.56.1.tar.xz
  make -C git-2.56.1 prefix="$HOME/.local/git-2.56.1" \
    NO_GETTEXT=1 NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 install
  CHECK_GIT_DIR="$HOME/.local/git-2.56.1/bin" scripts/check.sh --strict
  ```

- For the `windows` stage on macOS: the Windows SDK and CRT that
  [cargo-xwin](https://github.com/rust-cross/cargo-xwin) downloads into
  `~/Library/Caches/cargo-xwin/xwin` when it is first run, or `XWIN_DIR` for another place.
  The C code is compiled with the clang of Xcode's command line tools.
- For the `linux` stage: Docker. The first run builds the image `gitperoxide-linux:git<version>`
  with that git; the cargo registry and the build are kept in the volumes `gp-cargo` and
  `gp-target`.
