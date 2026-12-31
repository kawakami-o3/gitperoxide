//! Scenarios of clones where gitperoxide does something else than git on purpose, or that check
//! its own errors and what they leave behind.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gitperoxide::clone::{Error, Head, Outcome, Prepare};
use gitperoxide::{checkout, fetch, gix};
use gitperoxide_testsuite::clone::{Clone, Settings, clone, cloned, git_clone, options};
use gitperoxide_testsuite::fetch::{Repo, pack};
use gitperoxide_testsuite::git::{self, EntryKind, Format};
use gitperoxide_testsuite::server::{Auth, OnFetch, Redirect, Server};
use gitperoxide_testsuite::snapshot;
use gitperoxide_testsuite::tls::{self, TestCa};

/// A server with a repository that has `main`.
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    srv: Repo,
}

impl Fixture {
    fn new(format: Format) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = Repo::init(&dir.path().join("root/srv.git"), format, true);
        srv.commit("refs/heads/main", "c1");
        srv.commit("refs/heads/main", "c2");
        let server = Server::start(&dir.path().join("root"));
        Fixture { dir, server, srv }
    }

    fn url(&self) -> String {
        self.server.url("srv.git")
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("clone")
    }

    fn clone(&self, settings: Settings<'_>) -> Result<Outcome, Error> {
        clone(&self.url(), &self.path(), settings, |prepare| prepare)
    }

    /// Clone into no directory, and into an empty one, and check that it fails and leaves that.
    /// `before` is called before each.
    fn assert_leaves_nothing(
        &self,
        what: &str,
        before: impl Fn(&Fixture),
        run: impl Fn(&Fixture) -> Result<Outcome, Error>,
    ) -> Error {
        before(self);
        let err = run(self).expect_err(what);
        assert!(!self.path().exists(), "{what}");

        std::fs::create_dir(self.path()).expect("create directory");
        let identity = || {
            let metadata = std::fs::metadata(self.path()).expect("it is there");
            snapshot::inode_and_ctime(&metadata).0
        };
        let inode = identity();
        before(self);
        run(self).expect_err(what);
        assert_eq!(identity(), inode, "{what}");
        // This fails if there is something in it.
        std::fs::remove_dir(self.path()).expect("an empty directory");
        err
    }

    /// The same for a clone that fails before anything is sent.
    fn assert_refused(&self, what: &str, settings: Settings<'_>) {
        let requests = self.server.requests().len();
        let err = self.assert_leaves_nothing(what, |_| {}, |f| f.clone(settings));
        assert!(matches!(err, Error::Unsupported(_)), "{what}: {err:?}");
        assert_eq!(self.server.requests().len(), requests, "{what}");
    }
}

/// Sets the flag when it is dropped, so that a thread waiting for it ends after a panic too.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn outcomes_tell_what_was_made() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let outcome = f
            .clone(&[("clone.defaultRemoteName", "up")])
            .expect("cloned");
        let main = "refs/heads/main".try_into().expect("a ref name");
        assert_eq!(outcome.head, Head::Branch(main));
        assert_eq!(outcome.remote_name, "up");
        assert_eq!(outcome.url, f.url());
        assert_eq!(outcome.checkout.expect("checked out").files_written, 2);
        // The repository knows all that was written to its configuration.
        let repo = outcome.repository;
        assert_eq!(repo.object_hash().to_string(), format.as_str());
        let config = repo.config_snapshot();
        assert_eq!(config.string("branch.main.remote"), Some("up".into()));
        assert_eq!(
            repo.head_id().expect("a value").to_string(),
            f.srv.id("main")
        );
        assert_eq!(
            repo.workdir().map(|dir| dir.canonicalize().expect("there")),
            Some(f.path().canonicalize().expect("there"))
        );
        // It can be used at once.
        f.srv.commit("refs/heads/main", "c3");
        let fetched = fetch::prepare(&repo, "up".into())
            .with_http_client(Box::new(|builder| Ok(builder.no_proxy())))
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false));
        assert!(fetched.expect("fetched").is_complete());
    }
}

#[test]
fn directories_in_use_are_left_alone() {
    let f = Fixture::new(Format::Sha1);
    let refused = |what: &str| {
        let before = snapshot::worktree(f.dir.path());
        let err = f.clone(&[]).expect_err(what);
        assert!(matches!(err, Error::DestinationNotEmpty), "{what}: {err:?}");
        assert_eq!(snapshot::worktree(f.dir.path()), before, "{what}");
    };
    std::fs::write(f.path(), "x").expect("write file");
    refused("a file");
    std::fs::remove_file(f.path()).expect("remove file");
    std::fs::create_dir(f.path()).expect("create directory");
    std::fs::write(f.path().join(".DS_Store"), "x").expect("write file");
    refused("a directory with a file");
    std::fs::remove_file(f.path().join(".DS_Store")).expect("remove file");
    git::run(&f.path(), &["init", "--quiet"]);
    refused("a repository");
    assert!(f.path().join(".git/HEAD").exists());
    #[cfg(unix)]
    {
        std::fs::remove_dir_all(f.path()).expect("remove it");
        std::os::unix::fs::symlink("gone", f.path()).expect("create link");
        refused("a link that leads nowhere");
    }
    assert!(f.server.requests().is_empty());
}

#[test]
fn directories_above_are_created() {
    let f = Fixture::new(Format::Sha1);
    let path = f.dir.path().join("a/b/clone");
    let err = clone(&f.server.url("gone.git"), &path, &[], |prepare| prepare);
    assert!(matches!(err, Err(Error::Fetch(_))), "{err:?}");
    assert!(!path.exists() && path.parent().expect("a parent").exists());
    clone(&f.url(), &path, &[], |prepare| prepare).expect("cloned");
    git::fsck(&path);
}

/// File systems may keep the name as it is or compose it, and gix composes it on macOS. There, `git
/// fsck` of git 2.98 fails in a directory with such a name, also for a repository that git made, so
/// the directory is renamed first.
#[test]
fn directories_with_decomposed_names_are_used() {
    let f = Fixture::new(Format::Sha1);
    // A voiced letter as two characters.
    let path = f.dir.path().join("\u{30ab}\u{3099}");
    let outcome = clone(&f.url(), &path, &[], |prepare| prepare).expect("cloned");
    assert!(outcome.checkout.is_some());
    // Windows renames no directory with open files.
    drop(outcome);
    let renamed = f.dir.path().join("renamed");
    std::fs::rename(&path, &renamed).expect("rename the clone");
    git::fsck(&renamed);
}

/// The names of refs are not changed either.
#[test]
fn branches_with_decomposed_names_are_not_mistaken() {
    let f = Fixture::new(Format::Sha1);
    let name = "refs/heads/\u{30ab}\u{3099}";
    let id = f.srv.commit_on(None, "other");
    let composed = f.srv.id("main");
    std::fs::write(
        f.srv.git_dir.join("packed-refs"),
        format!(
            "# pack-refs with: peeled fully-peeled sorted \n\
             {id} {name}\n{composed} refs/heads/\u{30ac}\n"
        ),
    )
    .expect("write packed refs");
    std::fs::write(f.srv.git_dir.join("HEAD"), format!("ref: {name}\n")).expect("write HEAD");
    match f.clone(&[]) {
        Ok(_) => assert_eq!(git::run(&f.path(), &["rev-parse", "HEAD"]), id),
        Err(err) => {
            assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
            assert!(!f.path().exists());
        }
    }
}

#[test]
fn failures_leave_nothing() {
    let f = Fixture::new(Format::Sha1);
    let err = f.assert_leaves_nothing(
        "no repository",
        |_| {},
        |f| clone(&f.server.url("gone.git"), &f.path(), &[], |prepare| prepare),
    );
    assert!(
        matches!(err, Error::Fetch(fetch::Error::Handshake(_))),
        "{err:?}"
    );

    let err = f.assert_leaves_nothing(
        "nobody listens",
        |_| {},
        |f| clone("http://127.0.0.1:1/x", &f.path(), &[], |prepare| prepare),
    );
    assert!(matches!(err, Error::Fetch(_)), "{err:?}");

    f.server.require_auth("srv.git", Auth::Token("t".into()));
    let err = f.assert_leaves_nothing("credentials", |_| {}, |f| f.clone(&[]));
    assert!(
        matches!(err, Error::Fetch(fetch::Error::Authentication(_))),
        "{err:?}"
    );
}

#[test]
fn incomplete_packs_leave_nothing() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let tip = f.srv.id("main");
        for (what, objects) in [
            ("only the tip", Some(vec![tip.as_str()])),
            ("no pack", None),
        ] {
            let sent = match &objects {
                Some(objects) => pack(&f.srv, objects),
                None => b"PACK nonsense".to_vec(),
            };
            let err = f.assert_leaves_nothing(
                what,
                |f| f.server.on_fetch(OnFetch::Pack(sent.clone())),
                |f| f.clone(&[]),
            );
            let expected = matches!(
                (&err, &objects),
                (Error::Fetch(fetch::Error::Incomplete), Some(_))
                    | (Error::Fetch(fetch::Error::Pack(_)), None)
            );
            assert!(expected, "{what}: {err:?}");
        }
    }
}

#[test]
fn shallow_remotes_are_refused() {
    let f = Fixture::new(Format::Sha1);
    let tip = f.srv.id("main");
    std::fs::write(f.srv.git_dir.join("shallow"), format!("{tip}\n")).expect("write it");
    let err = f.assert_leaves_nothing("shallow", |_| {}, |f| f.clone(&[]));
    assert!(matches!(err, Error::Fetch(_)), "{err:?}");
}

#[test]
fn a_head_that_is_no_commit_leaves_nothing() {
    let f = Fixture::new(Format::Sha1);
    let blob = f.srv.id("main:c2");
    std::fs::write(f.srv.git_dir.join("refs/tags/blob"), format!("{blob}\n")).expect("write ref");
    std::fs::write(f.srv.git_dir.join("HEAD"), "ref: refs/tags/blob\n").expect("write HEAD");
    let err = f.assert_leaves_nothing("a blob", |_| {}, |f| f.clone(&[]));
    assert!(matches!(err, Error::Ref(_)), "{err:?}");
}

/// git makes `refs/remotes/origin/HEAD`, which is for a branch, point to the tag.
#[test]
fn a_tag_that_head_points_to_is_checked_out() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.srv.git(&["tag", "-a", "-m", "m", "v1", "main~1"]);
        std::fs::write(f.srv.git_dir.join("HEAD"), "ref: refs/tags/v1\n").expect("write HEAD");
        let outcome = f.clone(&[]).expect("cloned");
        let commit = f.srv.id("main~1");
        let id = gix::ObjectId::from_hex(commit.as_bytes()).expect("an id");
        assert_eq!(outcome.head, Head::Detached(id));
        let state = cloned(&f.path()).state();
        assert_eq!(state.head, format!("{commit}\n"));
        assert!(
            !state.refs.iter().any(|line| line.contains("origin/HEAD")),
            "{state:?}"
        );
    }
}

/// Its tracking ref would be `refs/remotes/origin/HEAD`. git leaves it in `packed-refs`, where the
/// symbolic ref hides it.
#[test]
fn a_branch_called_head_is_not_stored_where_the_head_of_the_remote_is() {
    let f = Fixture::new(Format::Sha1);
    f.srv.git(&["update-ref", "refs/heads/HEAD", "main~1"]);
    f.clone(&[]).expect("cloned");
    let repo = cloned(&f.path());
    assert_eq!(
        repo.git(&["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );
    let packed = std::fs::read_to_string(repo.git_dir.join("packed-refs")).expect("packed refs");
    assert!(!packed.contains("origin/HEAD"), "{packed}");
}

/// Interrupt the clone at each point, in the order they are reached.
#[test]
fn interrupted_clones_leave_nothing() {
    tls::install_crypto_provider();
    let f = Fixture::new(Format::Sha1);
    let run = |f: &Fixture, interrupt: &AtomicBool| {
        gitperoxide::clone::prepare(f.url().as_str().into(), f.path())
            .with_open_options(options(&[]))
            .with_http_client(Box::new(|builder| Ok(builder.no_proxy())))
            .execute(&mut gix::progress::Discard, interrupt)
    };
    let err = f.assert_leaves_nothing("at first", |_| {}, |f| run(f, &AtomicBool::new(true)));
    assert!(matches!(err, Error::Interrupted), "{err:?}");
    assert!(f.server.requests().is_empty());

    let interrupt = Arc::new(AtomicBool::new(false));
    let err = f.assert_leaves_nothing(
        "while receiving",
        |f| {
            interrupt.store(false, Ordering::SeqCst);
            let interrupt = interrupt.clone();
            let call = move || interrupt.store(true, Ordering::SeqCst);
            f.server.on_fetch(OnFetch::Call(Box::new(call)));
        },
        |f| run(f, &interrupt),
    );
    assert!(matches!(err, Error::Interrupted), "{err:?}");
}

/// Interrupted once the refs are written. The clone may be too quick for that at times.
#[test]
fn clones_interrupted_before_the_checkout_leave_nothing() {
    tls::install_crypto_provider();
    let f = Fixture::new(Format::Sha1);
    let packed = f.path().join(".git/packed-refs");
    for _ in 0..100 {
        let interrupt = AtomicBool::new(false);
        let done = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !packed.exists() && !done.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                interrupt.store(true, Ordering::SeqCst);
            });
            let _done = SetOnDrop(&done);
            gitperoxide::clone::prepare(f.url().as_str().into(), f.path())
                .with_open_options(options(&[]))
                .with_http_client(Box::new(|builder| Ok(builder.no_proxy())))
                .execute(&mut gix::progress::Discard, &interrupt)
        });
        match result {
            Ok(_) => std::fs::remove_dir_all(f.path()).expect("remove the clone"),
            Err(err) => {
                assert!(matches!(err, Error::Interrupted), "{err:?}");
                assert!(!f.path().exists());
                return;
            }
        }
    }
    panic!("no clone was interrupted");
}

/// Someone takes the clone for stuck, removes it, and makes another one there, with work in it.
#[test]
fn repositories_put_there_meanwhile_are_left_alone() {
    // Whether the first clone can go on, or fails.
    for shallow in [false, true] {
        for moved in [false, true] {
            let f = Fixture::new(Format::Sha1);
            let source = f.dir.path().join("root/second.git");
            git::run(
                f.dir.path(),
                &[
                    "clone",
                    "--quiet",
                    "--bare",
                    &git::shell_path(&f.srv.git_dir),
                    &git::shell_path(&source),
                ],
            );
            if shallow {
                let tip = f.srv.id("main") + "\n";
                std::fs::write(f.srv.git_dir.join("shallow"), tip).expect("write it");
            }
            let (dir, path, url) = (f.dir.path().to_owned(), f.path(), f.url());
            f.server.on_fetch(OnFetch::Call(Box::new(move || {
                if moved {
                    std::fs::rename(&path, dir.join("moved")).expect("move the clone");
                } else {
                    std::fs::remove_dir_all(&path).expect("remove the clone");
                }
                git::run(
                    &dir,
                    &["clone", "--quiet", &git::shell_path(&source), "clone"],
                );
                git::run(&path, &["remote", "set-url", "origin", &url]);
                git::commit(&path, "file", "work", "work");
                git::run(&path, &["branch", "work"]);
            })));
            let err = f.clone(&[]).expect_err("it is another repository");
            assert!(
                matches!(err, Error::Destination(_) | Error::Fetch(_)),
                "{err:?}"
            );
            let path = f.path();
            git::fsck(&path);
            assert_eq!(git::run(&path, &["log", "-1", "--format=%s"]), "work");
            assert_eq!(
                git::run(&path, &["rev-parse", "work"]),
                git::run(&path, &["rev-parse", "main"])
            );
            assert_eq!(git::run(&path, &["status", "--porcelain"]), "");
        }
    }
}

/// The same while the files are checked out. The clone may be too quick for that at times.
#[test]
fn files_put_there_during_the_checkout_are_left_alone() {
    // Windows does not move a directory with open files, so it may never happen there.
    let happened = (0..10).any(|_| replace_during_the_checkout());
    assert!(happened || cfg!(windows));
}

/// Returns whether the clone noticed it.
fn replace_during_the_checkout() -> bool {
    let f = Fixture::new(Format::Sha1);
    let names: Vec<String> = (0..3000).map(|number| format!("f{number:04}")).collect();
    let entries: Vec<_> = names
        .iter()
        .map(|name| (EntryKind::File, name.as_str(), "x"))
        .collect();
    let tree = git::tree(&f.srv.path, &entries);
    let commit = git::commit_tree(&f.srv.path, &tree, &[], "many");
    f.srv.git(&["update-ref", "refs/heads/main", &commit]);

    let other = f.dir.path().join("other");
    std::fs::create_dir(&other).expect("create directory");
    git::run(&other, &["init", "--quiet"]);
    std::fs::write(other.join("f2999"), "mine").expect("write file");
    let (path, moved) = (f.path(), f.dir.path().join("moved"));
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let (done, path) = (&done, &path);
        scope.spawn(move || {
            while !path.join("f0010").exists() && !done.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let _ = std::fs::rename(path, &moved).and_then(|()| std::fs::rename(&other, path));
        });
        let _done = SetOnDrop(done);
        f.clone(&[]).map(drop)
    });
    let Err(err) = result else {
        return false;
    };
    assert!(matches!(err, Error::Destination(_)), "{err:?}");
    assert_eq!(std::fs::read(path.join("f2999")).expect("there"), b"mine");
    assert!(path.join(".git/HEAD").exists());
    true
}

/// Nothing is made again where the directory is gone.
#[test]
fn directories_removed_while_connecting_are_not_made_again() {
    let f = Fixture::new(Format::Sha1);
    let path = f.path();
    let result = clone(&f.url(), &f.path(), &[], |prepare| {
        prepare.with_http_client(Box::new(move |builder| {
            let _ = std::fs::remove_dir_all(&path);
            Ok(builder.no_proxy())
        }))
    });
    assert!(matches!(result, Err(Error::Destination(_))), "{result:?}");
    assert!(!f.path().exists());
    f.clone(&[]).expect("cloned");
}

/// Files that another program puts there are neither overwritten nor removed.
#[test]
fn files_put_there_meanwhile_are_kept() {
    let f = Fixture::new(Format::Sha1);
    let file = f.path().join("c2");
    let put = |f: &Fixture| {
        let file = file.clone();
        let call = move || std::fs::write(&file, "mine").expect("write file");
        f.server.on_fetch(OnFetch::Call(Box::new(call)));
    };
    put(&f);
    let err = f.clone(&[]).expect_err("the file is in the way");
    let Error::Checkout {
        directory, source, ..
    } = err
    else {
        panic!("{err:?}");
    };
    assert_eq!(directory, f.path());
    assert!(
        matches!(source, checkout::Error::LocalChanges(_)),
        "{source:?}"
    );
    assert_eq!(std::fs::read(&file).expect("there"), b"mine");
    git::fsck(&f.path());

    // As documented, the checkout can be done again.
    check_out_again(&f.path(), options(&[]));
    assert_eq!(std::fs::read(&file).expect("there"), b"c2\n");

    // A clone that fails leaves the file, and so the directory.
    std::fs::remove_dir_all(f.path()).expect("remove the clone");
    let file_before = file.clone();
    let path = f.path();
    let tip = f.srv.id("main");
    std::fs::write(f.srv.git_dir.join("shallow"), format!("{tip}\n")).expect("write it");
    put(&f);
    assert!(matches!(f.clone(&[]), Err(Error::Fetch(_))));
    if path.exists() {
        assert_eq!(std::fs::read(file_before).expect("there"), b"mine");
        assert!(!path.join(".git").exists());
    }
}

fn check_out_again(path: &Path, options: gix::open::Options) {
    let repo = options.open(path).expect("open repository");
    let head = repo.head_id().expect("a value").detach();
    checkout::tree(&repo, head, checkout::Mode::Force)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("checked out");
    assert_eq!(git::run(path, &["status", "--porcelain"]), "");
}

#[test]
fn repositories_are_kept_if_the_files_cannot_be_checked_out() {
    let f = Fixture::new(Format::Sha1);
    let tree = git::tree(
        &f.srv.path,
        &[
            (EntryKind::File, ".gitattributes", "*.bin filter=lfs\n"),
            (EntryKind::File, "a.bin", "a pointer"),
        ],
    );
    let commit = git::commit_tree(&f.srv.path, &tree, &[], "lfs");
    f.srv.git(&["update-ref", "refs/heads/main", &commit]);
    let err = f
        .clone(&[("filter.lfs.smudge", "false")])
        .expect_err("the filter is not run");
    assert!(
        matches!(
            err,
            Error::Checkout {
                source: checkout::Error::Unsupported(_),
                ..
            }
        ),
        "{err:?}"
    );
    git::fsck(&f.path());
    assert!(!f.path().join("a.bin").exists());
    check_out_again(&f.path(), gix::open::Options::isolated());
    assert_eq!(
        std::fs::read(f.path().join("a.bin")).expect("there"),
        b"a pointer"
    );
}

#[test]
fn unsupported_settings_are_refused_before_connecting() {
    let f = Fixture::new(Format::Sha1);
    for of in [
        &[("remote.origin.url", "http://127.0.0.1:1/other")][..],
        &[
            ("clone.defaultRemoteName", "up"),
            ("remote.up.url", "http://127.0.0.1:1/other"),
        ],
        &[("clone.defaultRemoteName", "a..b")],
        &[("clone.defaultRemoteName", "")],
        &[("branch.autoSetupRebase", "maybe")],
        &[("gitoxide.core.refsNamespace", "n")],
        &[("fetch.fsckObjects", "true")],
        &[("core.sharedRepository", "group")],
        &[("protocol.http.allow", "never")],
        &[("url.ssh://h/.insteadOf", "http://")],
        &[("url.http://user:pass@h/.insteadOf", "http://")],
        &[
            ("hook.x.event", "post-checkout"),
            ("hook.x.command", "true"),
        ],
        &[
            ("hook.x.event", "post-index-change"),
            ("hook.x.command", "true"),
        ],
        &[
            ("hook.x.event", "reference-transaction"),
            ("hook.x.command", "true"),
        ],
    ] {
        f.assert_refused(&format!("{of:?}"), of);
    }
}

#[test]
fn credentials_in_urls_are_refused_before_they_are_written() {
    let f = Fixture::new(Format::Sha1);
    let port = f.server.port();
    let plain = f.url();
    for url in [
        format!("http://token@127.0.0.1:{port}/srv.git"),
        format!("http://user:token@127.0.0.1:{port}/srv.git"),
        format!("HTTP://token@127.0.0.1:{port}/srv.git"),
        format!("http::http://token@127.0.0.1:{port}/srv.git"),
    ] {
        // Even if the URL is rewritten to one without them.
        let key = format!("url.{plain}.insteadOf");
        let settings = [(key.as_str(), url.as_str())];
        let err = clone(&url, &f.dir.path().join("a/b"), &settings, |prepare| {
            prepare
        })
        .expect_err("refused");
        assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("token"), "{err:?}");
        assert!(!f.dir.path().join("a").exists());
    }
    assert!(f.server.requests().is_empty());
}

#[test]
fn urls_are_rewritten() {
    let f = Fixture::new(Format::Sha1);
    let key = format!("url.{}.insteadOf", f.server.url(""));
    let settings = [(key.as_str(), "git@example.com:")];
    let outcome = clone("git@example.com:srv.git", &f.path(), &settings, |prepare| {
        prepare
    })
    .expect("cloned");
    assert_eq!(outcome.url, f.url());
    let repo = cloned(&f.path());
    assert_eq!(
        repo.git(&["config", "remote.origin.url"]),
        "git@example.com:srv.git"
    );
    git_clone(f.dir.path(), &settings, "git@example.com:srv.git", "of-git");
    let of_git = cloned(&f.dir.path().join("of-git"));
    assert_eq!(repo.state(), of_git.state());
}

#[test]
fn negative_refspecs_apply() {
    let f = Fixture::new(Format::Sha1);
    f.srv.git(&["branch", "other", "main~1"]);
    let settings = [("remote.origin.fetch", "^refs/heads/main")];
    let outcome = f.clone(&settings).expect("cloned");
    assert!(matches!(outcome.head, Head::Detached(_)));
    let state = cloned(&f.path()).state();
    assert_eq!(state.head.trim(), f.srv.id("main"));
    assert!(!state.refs.iter().any(|line| line.contains("main")));
    assert!(state.refs.iter().any(|line| line.contains("origin/other")));
}

#[test]
fn outcomes_do_not_show_secrets() {
    let f = Fixture::new(Format::Sha1);
    let url = f.url() + "?token=SECRET";
    let shown = match clone(&url, &f.path(), &[], |prepare| prepare) {
        Ok(outcome) => format!("{outcome:?}"),
        Err(err) => {
            let mut shown = format!("{err} {err:?}");
            let mut source = std::error::Error::source(&err);
            while let Some(err) = source {
                shown.push_str(&format!("{err} {err:?}"));
                source = err.source();
            }
            shown
        }
    };
    assert!(!shown.contains("SECRET"), "{shown}");
}

#[test]
fn templates_that_change_the_repository_are_refused() {
    for name in ["config", "Config", "HEAD", "objects", "packed-refs"] {
        let f = Fixture::new(Format::Sha1);
        let template = f.dir.path().join("template");
        std::fs::create_dir(&template).expect("create directory");
        std::fs::write(template.join(name), "x").expect("write file");
        f.assert_refused(name, &[("init.templateDir", &git::shell_path(&template))]);
    }
}

#[test]
fn hooks_are_not_run() {
    let f = Fixture::new(Format::Sha1);
    let ran = f.dir.path().join("ran");
    let template = f.dir.path().join("template");
    std::fs::create_dir_all(template.join("hooks")).expect("create directory");
    for event in [
        "post-checkout",
        "post-index-change",
        "reference-transaction",
    ] {
        let hook = template.join("hooks").join(event);
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho ran >> '{}'\n", git::shell_path(&ran)),
        )
        .expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let executable = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&hook, executable).expect("make it executable");
        }
        let path = git::shell_path(&template);
        f.assert_refused(event, &[("init.templateDir", &path)]);
        let hooks = git::shell_path(&template.join("hooks"));
        f.assert_refused(event, &[("core.hooksPath", &hooks)]);
        clone(
            &f.url(),
            &f.path(),
            &[("init.templateDir", &path)],
            |prepare| prepare.skip_hooks(true),
        )
        .expect("cloned");
        assert!(f.path().join(".git/hooks").join(event).exists());
        std::fs::remove_dir_all(f.path()).expect("remove the clone");
        std::fs::remove_file(&hook).expect("remove the hook");
    }
    assert!(!ran.exists());
}

#[test]
fn committers_are_needed_only_for_reflogs() {
    let f = Fixture::new(Format::Sha1);
    let clone_with = |settings: &[&str]| {
        let options = gix::open::Options::isolated().config_overrides(settings.iter().copied());
        clone(&f.url(), &f.path(), &[], |prepare| {
            prepare.with_open_options(options)
        })
    };
    clone_with(&[]).expect("the identity is made up");
    std::fs::remove_dir_all(f.path()).expect("remove the clone");

    // An empty name cannot be used. This is known before anything is received.
    let requests = f.server.requests().len();
    let err = clone_with(&["user.name="]).expect_err("refused");
    assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
    assert_eq!(f.server.requests().len(), requests + 2);
    assert!(!f.path().exists());

    clone_with(&["user.name=", "core.logAllRefUpdates=false"]).expect("no reflogs are written");
}

/// Of several clones into one directory at the same time, one succeeds, and is not damaged by the
/// others.
#[test]
fn clones_into_the_same_directory_do_not_disturb_each_other() {
    let f = Fixture::new(Format::Sha1);
    for _ in 0..5 {
        let results: Vec<Result<(), Error>> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| f.clone(&[]).map(drop)))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().expect("no panic"))
                .collect()
        });
        let (ok, failed): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert_eq!(ok.len(), 1, "{failed:?}");
        for result in failed {
            assert!(
                matches!(result, Err(Error::DestinationNotEmpty)),
                "{result:?}"
            );
        }
        git::fsck(&f.path());
        assert_eq!(git::run(&f.path(), &["status", "--porcelain"]), "");
        std::fs::remove_dir_all(f.path()).expect("remove the clone");
    }
}

/// Run the test `name`, which does nothing otherwise, in a process in `dir` with the environment
/// `env`.
fn in_child(name: &str, dir: &Path, env: &[(&str, &Path)]) {
    let mut cmd = Command::new(std::env::current_exe().expect("the test binary"));
    git::isolate(&mut cmd);
    // gitperoxide does not read the form that git gets here.
    cmd.env_remove("GIT_COMMITTER_DATE")
        .args(["--exact", name, "--nocapture"])
        .current_dir(dir)
        .envs(env.iter().copied());
    let out = cmd.output().expect("run the test binary");
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

const CHILD_URL: &str = "GITPEROXIDE_TEST_CLONE_URL";
const CHILD_DIRECTORY: &str = "GITPEROXIDE_TEST_CLONE_DIRECTORY";

/// Clones with gix's default options, in the process of [`in_child()`].
#[test]
fn child_clone() {
    let (Some(url), Some(directory)) = (
        std::env::var_os(CHILD_URL),
        std::env::var_os(CHILD_DIRECTORY),
    ) else {
        return;
    };
    let url = url.into_string().expect("UTF-8");
    clone(&url, Path::new(&directory), &[], |prepare: Prepare| {
        prepare.with_open_options(gix::open::Options::default())
    })
    .expect("cloned");
}

/// git sets such variables for hooks, where they name another repository.
#[test]
fn variables_that_name_another_repository_are_not_followed() {
    let f = Fixture::new(Format::Sha1);
    let other = Repo::init(&f.dir.path().join("other"), Format::Sha1, false);
    git::commit(&other.path, "file", "content", "message");
    let template = f.dir.path().join("template");
    std::fs::create_dir(&template).expect("create directory");
    std::fs::write(template.join("from-template"), "x").expect("write file");
    let before = (
        snapshot::worktree(&other.path),
        snapshot::worktree(&other.git_dir),
    );
    let url = f.url();
    in_child(
        "child_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, &f.path()),
            ("GIT_DIR", &other.git_dir),
            ("GIT_WORK_TREE", &other.path),
            ("GIT_INDEX_FILE", &other.git_dir.join("index")),
            ("GIT_OBJECT_DIRECTORY", &other.git_dir.join("objects")),
            ("GIT_NAMESPACE", Path::new("n")),
            ("GIT_TEMPLATE_DIR", &template),
        ],
    );
    let after = (
        snapshot::worktree(&other.path),
        snapshot::worktree(&other.git_dir),
    );
    assert!(before == after, "the other repository changed");
    git::fsck(&f.path());
    assert_eq!(git::run(&f.path(), &["status", "--porcelain"]), "");
    assert_eq!(
        git::run(&f.path(), &["rev-parse", "HEAD"]),
        f.srv.id("main")
    );
    assert!(f.path().join(".git/from-template").exists());
}

/// With the settings in a file, those of the repository come after them.
#[test]
fn settings_of_files_are_followed() {
    let f = Fixture::new(Format::Sha1);
    f.srv.git(&["branch", "topic", "main~1"]);
    f.srv.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]);
    let settings = [
        ("remote.origin.fetch", "+refs/heads/topic:refs/extra/topic"),
        ("branch.autoSetupRebase", "always"),
        ("core.logAllRefUpdates", "always"),
        ("protocol.version", "2"),
    ];
    let url = f.url();
    let out = git_clone(f.dir.path(), &settings, &url, "of-git");
    assert!(out.status.success(), "{out:?}");
    in_child(
        "child_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, &f.path()),
            ("GIT_CONFIG_GLOBAL", &f.dir.path().join("git-global-config")),
        ],
    );
    let own = Clone::read(&f.path());
    let of_git = Clone::read(&f.dir.path().join("of-git"));
    assert_eq!(own, of_git);
}

/// The files of a clone are written with the global attribute file, as with git.
#[test]
fn the_global_attribute_file_applies() {
    let f = Fixture::new(Format::Sha1);
    let url = f.url();
    let config_home = f.dir.path().join("config-home");
    std::fs::create_dir_all(config_home.join("git")).expect("create directory");
    std::fs::write(config_home.join("git/attributes"), "* text eol=crlf\n")
        .expect("write attributes");
    let mut cmd = Command::new("git");
    git::isolate(&mut cmd);
    let out = cmd
        .current_dir(f.dir.path())
        .env("XDG_CONFIG_HOME", &config_home)
        .args(["clone", "--quiet", &url, "of-git"])
        .output()
        .expect("run git");
    assert!(out.status.success(), "{out:?}");
    in_child(
        "child_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, &f.path()),
            ("XDG_CONFIG_HOME", &config_home),
        ],
    );
    let own = snapshot::worktree(&f.path());
    assert_eq!(own, snapshot::worktree(&f.dir.path().join("of-git")));
    let crlf = own.iter().any(|item| match &item.kind {
        snapshot::ItemKind::File { content, .. } => content.ends_with(b"\r\n"),
        _ => false,
    });
    assert!(crlf, "nothing was converted: {own:?}");
}

#[test]
fn an_empty_template_directory_means_none() {
    let f = Fixture::new(Format::Sha1);
    let url = f.url();
    in_child(
        "child_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, &f.path()),
            ("GIT_TEMPLATE_DIR", Path::new("")),
        ],
    );
    assert!(!f.path().join(".git/hooks").exists());
    git::fsck(&f.path());
}

/// Nothing is looked up in `PATH`, and the directory may be relative.
#[test]
fn no_git_is_needed() {
    let f = Fixture::new(Format::Sha1);
    let empty = f.dir.path().join("empty");
    std::fs::create_dir(&empty).expect("create directory");
    let url = f.url();
    in_child(
        "child_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, Path::new("clone")),
            ("PATH", &empty),
        ],
    );
    git::fsck(&f.path());
    assert_eq!(git::run(&f.path(), &["status", "--porcelain"]), "");
}

/// The configuration of the user is read with the default options, and files it includes only for
/// repositories with a remote of some URL cannot lead the clone, and its credentials, elsewhere.
#[test]
fn urls_of_included_files_are_refused() {
    let f = Fixture::new(Format::Sha1);
    let included = f.dir.path().join("included");
    std::fs::write(
        &included,
        "[remote \"origin\"]\nurl = http://127.0.0.1:1/other\n",
    )
    .expect("write file");
    let global = f.dir.path().join("global");
    std::fs::write(
        &global,
        format!(
            "[includeIf \"hasconfig:remote.*.url:http://127.0.0.1:*/**\"]\npath = {}\n",
            git::shell_path(&included)
        ),
    )
    .expect("write file");
    let url = f.url();
    in_child(
        "child_refused_clone",
        f.dir.path(),
        &[
            (CHILD_URL, Path::new(&url)),
            (CHILD_DIRECTORY, &f.path()),
            ("GIT_CONFIG_GLOBAL", &global),
        ],
    );
    assert!(f.server.requests().is_empty());
}

#[test]
fn child_refused_clone() {
    let (Some(url), Some(directory)) = (
        std::env::var_os(CHILD_URL),
        std::env::var_os(CHILD_DIRECTORY),
    ) else {
        return;
    };
    let url = url.into_string().expect("UTF-8");
    let directory = Path::new(&directory);
    let result = clone(&url, directory, &[], |prepare| {
        prepare.with_open_options(gix::open::Options::default())
    });
    assert!(
        matches!(&result, Err(Error::Unsupported(what)) if what.contains("another URL")),
        "{result:?}"
    );
    assert!(!directory.exists());
}

/// Two TLS servers for the same repositories.
struct Secure {
    f: Fixture,
    ca: TestCa,
    main: Server,
    other: Server,
}

impl Secure {
    fn new() -> Secure {
        let f = Fixture::new(Format::Sha1);
        let ca = TestCa::new(f.dir.path());
        let root = f.dir.path().join("root");
        Secure {
            main: Server::start_tls(&root, &ca),
            other: Server::start_tls(&root, &ca),
            f,
            ca,
        }
    }

    /// Clone with a callback that gives the token to whoever asks, and check that only the server
    /// of the URL got it. Returns how often the callback was asked, too.
    fn clone(&self) -> (Result<Outcome, Error>, usize) {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        let authenticate = move |action| {
            use gix::credentials::helper::Action;
            let Action::Get(context) = action else {
                return Ok(None);
            };
            count.fetch_add(1, Ordering::SeqCst);
            Ok(Some(gix::credentials::protocol::Outcome {
                credentials: gix::sec::identity::Credentials::UsernamePassword {
                    username: "tok".into(),
                    password: String::new(),
                    oauth_refresh_token: None,
                },
                next: context.into(),
            }))
        };
        let url = self.main.url("srv.git");
        let result = clone(&url, &self.f.path(), &[], |prepare| {
            prepare
                .with_http_client(tls::client_trusting(self.ca.ca_file()))
                .with_credentials(Box::new(authenticate))
        });
        for server in [&self.other, &self.f.server] {
            assert!(
                server
                    .requests()
                    .iter()
                    .all(|request| request.authorization.is_none()),
                "credentials were sent elsewhere"
            );
        }
        assert_eq!(self.f.path().exists(), result.is_ok());
        (result, asked.load(Ordering::SeqCst))
    }
}

fn redirect(to: String, methods: &[&str]) -> Redirect {
    Redirect {
        status: 307,
        to,
        exact: false,
        methods: methods.iter().map(|method| (*method).to_owned()).collect(),
    }
}

#[test]
fn credentials_are_used() {
    let s = Secure::new();
    s.main.require_auth("srv.git", Auth::Token("tok".into()));
    let (result, asked) = s.clone();
    result.expect("cloned");
    assert_eq!(asked, 1);
    let config = std::fs::read_to_string(s.f.path().join(".git/config")).expect("readable");
    assert!(!config.contains("tok"), "{config}");
}

/// The URL as the configuration has it decides which helper is configured, and none is started.
#[test]
fn credential_helpers_are_not_run_unless_asked_for() {
    let f = Fixture::new(Format::Sha1);
    f.server
        .require_auth("srv.git", Auth::Token("token".into()));
    let ran = f.dir.path().join("ran");
    let helper = format!("!echo ran >> '{}'; :", git::shell_path(&ran));
    let settings = [("credential.helper", helper.as_str())];
    let result = f.clone(&settings);
    assert!(
        matches!(result, Err(Error::Fetch(fetch::Error::Authentication(_)))),
        "{result:?}"
    );
    assert!(!ran.exists());
}

#[test]
fn credentials_are_not_sent_to_another_host() {
    // The other server asks for them.
    let s = Secure::new();
    s.other.require_auth("srv.git", Auth::Token("tok".into()));
    s.main
        .redirect("srv.git", redirect(s.other.url("srv.git"), &[]));
    let (result, asked) = s.clone();
    assert!(
        matches!(result, Err(Error::Fetch(fetch::Error::Authentication(_)))),
        "{result:?}"
    );
    assert_eq!(asked, 0);

    // The server redirects once it has accepted them.
    for methods in [&["GET"][..], &["POST"]] {
        let s = Secure::new();
        s.main.require_auth("srv.git", Auth::Token("tok".into()));
        s.main
            .redirect("srv.git", redirect(s.other.url("srv.git"), methods));
        // That no credentials are sent elsewhere is checked there, whether this works or not.
        let (result, asked) = s.clone();
        assert!(asked <= 1, "{result:?}");
    }
}
