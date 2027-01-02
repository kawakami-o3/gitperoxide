//! A receive-pack client over HTTP(S) (protocol v0/v1).
//!
//! A push sends any number of updates that create, update or delete refs, each under an
//! [`Expect`], optionally atomically and with push options. A new value that leads to neither a
//! commit nor a tag pointing to one is rejected with [`Error::Unsupported`] before any update is
//! sent: after the handshake, or before connecting if the remote has several push URLs.
//!
//! # Where a push goes
//!
//! [`prepare()`] pushes to every push URL of a configured remote, and [`prepare_url()`] to one
//! URL. The remotes and URL rewrites (`url.<base>.insteadOf` and `pushInsteadOf`) are read from
//! the repository's configuration as git reads them, from the snapshot gix made when the
//! repository was opened; changes made with `config_snapshot_mut()` apply. Three things that gix
//! reads differently remain: `GIT_CONFIG_PARAMETERS`, with which `git -c` passes settings to the
//! programs it runs, is not read, and `includeIf "hasconfig:remote.*.url:"` follows gix's rules.
//! `includeIf "worktree:"` and `includeIf "hostname:"`, which are new in git 2.56 and 2.98, are not
//! followed.
//!
//! A push fails with [`Error::Unsupported`] before anything is sent if
//!
//! - gix does not fully trust the repository, such as one owned by another user that
//!   `safe.directory` does not list, where git refuses to work,
//! - the refs or objects are stored in another format than files (`extensions.refStorage` and
//!   `extensions.objectStorage`, or `GIT_REF_STORAGE_FORMAT`, `GIT_REFERENCE_BACKEND` and
//!   `GIT_OBJECT_STORAGE_FORMAT`), which gix does not read,
//! - the settings of any remote, branch or URL rewrite have a value, or lack one, on which git
//!   fails when it reads them,
//! - `remotes.<name>` makes the name a group of remotes, `remote.<name>.vcs` names a program for
//!   the push, or `remote.<name>.mirror` is true, with which git refuses to push given refs,
//! - `transfer.credentialsInUrl` or `protocol.allow` (also per protocol, and
//!   `GIT_ALLOW_PROTOCOL`) forbids the URL,
//! - git would run a `pre-push` hook, or whether it would cannot be read from the settings of
//!   hooks, unless [`Prepare::skip_hooks()`] is used,
//! - an update has a remote-tracking ref (see below), and git would run a `reference-transaction`
//!   hook when it writes it (unless [`Prepare::skip_hooks()`] is used), the repository is shared
//!   with a group (`core.sharedRepository`), or a reflog line is to be written and the committer
//!   is one that git changes before it writes it: an empty name or e-mail address, one with
//!   characters that git leaves out (`<x@example.com>`), or a `GIT_COMMITTER_DATE` that is not of
//!   the form `@<seconds> <offset>`. As in [`fetch`](crate::fetch), any update counts, since the
//!   remote may accept each.
//!
//! A value of `push.gpgSign` or `push.pushOption` on which git fails is an [`Error::Configure`]
//! before anything is sent.
//!
//! Hooks are looked for with the configuration that the repository was opened with: one opened with
//! [`gix::open::Options::isolated()`] does not tell of hooks of the global configuration or of
//! included files. Settings of hooks that cannot be read are those on which git fails,
//! `core.hooksPath` below `%(prefix)/`, and any `includeIf "worktree:"` or
//! `includeIf "hostname:"`, which may lead to hooks.
//!
//! git runs a `reference-transaction` hook after the remote changed, and stops with the
//! remote-tracking refs not written if it fails. Unlike `git push --no-verify`,
//! [`Prepare::skip_hooks()`] skips it too.
//!
//! # Settings of `git push`
//!
//! - `push.gpgSign` is read as git reads it. A push git would sign is refused with
//!   [`Error::Unsupported`] after the handshake, since signing runs a program such as `gpg`: one
//!   with something to send to a remote that advertises `push-cert`, with `true` or `if-asked`.
//!   With `true`, a remote that does not advertise it fails the push as in git. To push without
//!   signing, change the setting with `config_snapshot_mut()`.
//! - `push.pushOption` is sent where no options are given with [`Prepare::push_options()`].
//! - `push.recurseSubmodules` and `submodule.recurse` are read as git reads them, the last value
//!   of either counting; see [Submodules](#submodules). A value git fails on is an
//!   [`Error::Configure`] before connecting.
//! - Settings that only change how much is sent are not read: `push.negotiate`,
//!   `push.useBitmaps`, and `transfer.advertiseSID`. `push.useForceIfIncludes` applies only to a
//!   `--force-with-lease` without an expected value, which an [`Expect`] always has.
//! - Settings that choose the updates (`push.default`, `push.followTags`,
//!   `push.autoSetupRemote`, `remote.<name>.push` and others) are not used, since the caller gives
//!   them.
//!
//! `http.extraHeader` and `http.followRedirects` are read for the push URL from `[http]` and the
//! `[http "<url>"]` sections that match it, and `credential.*` from `[credential]` and the
//! `[credential "<url>"]` sections, with git's rules for matching URLs. As in git, a value of
//! `http.*` is passed over, unread, after a section that matches the URL more closely, and the
//! headers add up in the order of the sections. Sections from files gix does not trust are not
//! read.
//!
//! A value of any `http.*` setting for the URL on which git fails as it reads it, such as an
//! `http.lowSpeedLimit` that is not a number, is an [`Error::Configure`] before connecting, also
//! where the setting is not used. Only an `http.sslBackend` that git was not built with is not
//! known.
//!
//! # Settings of the HTTP client
//!
//! These say how the client verifies the remote and identifies itself, for a push as for a
//! [`fetch`](crate::fetch), a [`clone`](crate::clone) and a [`pull`](crate::pull). They are chosen
//! by URL as above, and the variables count more than any setting, as in git. Values from
//! `git -c` (`GIT_CONFIG_PARAMETERS`) are not read.
//!
//! - `http.sslCAInfo` (`GIT_SSL_CAINFO`): trust the certificates in this file, and not those of the
//!   system.
//! - `http.sslCAPath` (`GIT_SSL_CAPATH`): trust those in the files of this directory that are named
//!   by a hash (`<8 hexadecimal digits>.0`, `.1` and so on), too.
//! - `http.sslVerify=false` (`GIT_SSL_NO_VERIFY`, whatever its value is): **verify neither the
//!   certificate nor the name of the remote**.
//! - `http.sslCert` and `http.sslKey` (`GIT_SSL_CERT` and `GIT_SSL_KEY`): send this client
//!   certificate. Without a key, it is read from the file of the certificate.
//! - `http.sslVersion=tlsv1.3` (`GIT_SSL_VERSION`): speak nothing older. Versions before 1.2 are
//!   never spoken, and the other values change nothing.
//! - `http.version=HTTP/1.1`: speak no other version.
//!
//! They need a feature of this crate that enables TLS (`rustls`, `rustls-no-provider` or
//! `native-tls`), also where another crate enables it in reqwest. Files are read, and a client is
//! built to check them, before connecting: a file that is missing or cannot be used is an
//! [`Error::Configure`]. Relative paths start at the top of the worktree, or the current directory
//! in a bare repository and for a clone.
//!
//! [`Error::Unsupported`] refuses what cannot be followed, and would make the connection less
//! strict, or another one, if it was passed over:
//!
//! - `http.pinnedPubkey`, encrypted keys and `http.sslCertPasswordProtected`, a
//!   `http.sslCertType` or `http.sslKeyType` other than `PEM`, and paths below `%(prefix)/`,
//! - with `native-tls`, keys that are not in PKCS #8 (`BEGIN PRIVATE KEY`), and `tlsv1.3` on macOS.
//!   There, it reads RSA keys only, and others are an [`Error::Configure`],
//! - settings of TLS, also `http.proxySSLCert` and `http.proxySSLCAInfo`, where a proxy over https
//!   is used for the remote, as the client has one set of settings for both, where git has two. If
//!   such a proxy could only be used after a redirect, no redirect is followed instead,
//! - `http.curloptResolve`. An empty `http.<url>.curloptResolve` for the URL takes it back, and
//!   the client can be given the address in [`Prepare::with_http_client()`].
//!
//! For an `http://` URL, the settings of TLS that cannot be followed do not fail the connection, as
//! git does not use them either. Instead, no redirect is followed, which may lead to https. This
//! does not hold for `http.proxySSLCert` and `http.proxySSLCAInfo`, which git uses for the proxy.
//!
//! [`Prepare::skip_tls_settings()`] passes over the settings of TLS. Applications that choose the
//! certificates to trust themselves need it.
//!
//! These are not followed. The client does without them, or is given them in
//! [`Prepare::with_http_client()`]:
//!
//! - `http.sslCipherList` and `http.schannelCheckRevoke`. Where they restrict what git accepts,
//!   this client is less strict,
//! - `http.sslBackend`, as a feature chooses the implementation. git's rules for `schannel` apply:
//!   on Windows, `http.sslCAInfo` is used with it only if `http.schannelUseSSLCAInfo` is true,
//!   `http.sslCAPath` is not used, and `http.sslCert` is refused. Elsewhere it is an
//!   [`Error::Configure`],
//! - `http.lowSpeedLimit` and `http.lowSpeedTime`, `http.userAgent`, `http.cookieFile`,
//!   `http.saveCookies`, `http.emptyAuth`, `http.delegation`, `http.proactiveAuth`, `~/.netrc`, and
//!   settings of sizes, retries and connections.
//!
//! The variables without an equal in gix, `GIT_SSL_CERT`, `GIT_SSL_KEY`, `GIT_SSL_CAPATH`,
//! `GIT_SSL_CERT_TYPE`, `GIT_SSL_KEY_TYPE`, `GIT_SSL_CERT_PASSWORD_PROTECTED`, `GIT_PROXY_SSL_CERT`
//! and `GIT_PROXY_SSL_CAINFO`, are read from the environment of the process, also if the repository
//! was opened without permission to read it.
//! An override of `gitoxide.http.sslNoVerify` at the opening of the repository
//! (`gix::open::Options::config_overrides()`) counts more than `GIT_SSL_NO_VERIFY`, and with
//! `false` leaves the decision to `http.sslVerify`. Do not write it with `config_snapshot_mut()`,
//! where it cannot always be told from the variable or a file. To verify whatever git says, use
//! [`Prepare::skip_tls_settings()`].
//!
//! On Linux, the certificates of the system are those that the variables `SSL_CERT_FILE` and
//! `SSL_CERT_DIR` name, if they are set.
//!
//! ## Proxies
//!
//! The proxy is the first of these that is set. An empty value is for no proxy, whatever comes
//! after it:
//!
//! 1. `remote.<name>.proxy`. For a push to a URL, or a fetch from one, `<name>` is the URL as it
//!    is given,
//! 2. `http.proxy`, or `http.<url>.proxy` for the URL,
//! 3. the variable `https_proxy` or `HTTPS_PROXY` for an `https://` URL, and `http_proxy` for an
//!    `http://` one (`HTTP_PROXY` is not read, except on Windows),
//! 4. the variable `all_proxy` or `ALL_PROXY`.
//!
//! The same proxy is used after a redirect. If none is set, a redirect from http to https uses
//! `https_proxy`. Where that cannot be used, no redirect is followed. A proxy of the system, as set
//! in macOS or Windows, is not used, as with git.
//!
//! The variables are read when the repository is opened. With options that do not permit it, such
//! as `gix::open::Options::isolated()`, they are not used, and the connection is direct without a
//! setting.
//!
//! The value is `[<scheme>://][<user>[:<password>]@]<host>[:<port>]`, with the schemes `http` (the
//! default), `https`, `socks4` or `socks`, `socks4a`, `socks5` and `socks5h`. The port is 1080, or
//! 443 for `https`, if there is none. Another value is an [`Error::Configure`], or an
//! [`Error::Unsupported`] if it is not ASCII. Without a feature that enables TLS, connections
//! through a proxy other than an `http` one fail.
//!
//! No proxy is used for the hosts of `no_proxy` or `NO_PROXY`, separated by commas: names, which
//! include those below them, addresses, networks (`10.0.0.0/8`), or `*` alone for all.
//!
//! The user name and password are sent to an HTTP proxy **with the method basic from the first
//! request on**. git waits until the proxy asks, and then chooses the strongest method, unless
//! `http.proxyAuthMethod` (`remote.<name>.proxyAuthMethod`, `GIT_HTTP_PROXY_AUTHMETHOD`) is
//! `basic`. **A proxy that does not take basic cannot be used with a user name**: it is an
//! [`Error::Unsupported`] with `digest`, `negotiate` or `ntlm` in this setting, and an
//! [`Error::Authentication`] once the proxy refuses it otherwise. Also unsupported are a user name
//! for SOCKS 4 and the path of a Unix socket.
//!
//! For a user name without a password, [`Prepare::with_credential_helpers()`] has the credential
//! helpers asked, as git does. The callback of [`Prepare::with_credentials()`] is not called for a
//! proxy, and the operation fails with [`Error::Authentication`].
//!
//! To choose the proxy in the application, open the repository with an override
//! (`gix::open::Options::config_overrides()`): `remote.<name>.proxy=<value>` for a remote with a
//! name, and `http.<url>.proxy=<value>` with the URL after rewriting where a URL is given, for
//! which the former would make a remote of that name. An empty `gitoxide.http.noProxy` takes the
//! place of `no_proxy`. Or leave it to the client with [`Prepare::skip_proxy_settings()`].
//!
//! # Submodules
//!
//! With `push.recurseSubmodules=check`, git refuses a push that refers to commits of submodules
//! that no remote has, and so does this push, with [`Error::UnpushedSubmodules`] before
//! connecting. The commits checked are those of the updates (tags peeled, deletions and objects
//! that do not lead to a commit left out) and their history, less what the remote-tracking refs
//! of the remote reach, those under `refs/remotes/<remote>/`, where `<remote>` is the name of the
//! remote, or for a push to a URL, the URL as given. Each commit counts the gitlinks it changes
//! against its parent; a merge, those that differ from all its parents; a commit without parents,
//! none.
//!
//! A submodule is found by the name `.gitmodules` of that commit gives its path, and checked at
//! the path that the worktree's `.gitmodules` gives that name. It needs pushing if it has the
//! commits, reaches them from a ref or the `HEAD` of a worktree, has remote-tracking refs, and
//! none of these, of any remote, reach them all. A submodule that is not checked out, lacks the
//! commits, or has no remote-tracking refs does not, as in git.
//!
//! `on-demand`, and `submodule.recurse=true`, make git push those submodules first; that runs
//! `git push` in them, and the push fails with [`Error::Unsupported`] if one needs pushing, and
//! otherwise goes on. `only` pushes the submodules and not the updates, and is refused with
//! [`Error::Unsupported`]. A repository without a worktree is not checked, as in git.
//!
//! To push without the check, set `push.recurseSubmodules` to `false` with
//! `config_snapshot_mut()`, and also `submodule.recurse` if it is set: gix writes the value in the
//! last `[push]` section, and a later `submodule.recurse=true` would still count.
//!
//! # Shallow repositories
//!
//! As git does, a push from a shallow repository sends the commits at the shallow boundary before
//! the updates, and the history past the boundary counts neither for the fast-forward check nor
//! for what is sent. A remote that lacks the history past the boundary refuses the push, or takes
//! the boundary, as its `receive.shallowUpdate` says.
//!
//! The boundary is the one that gix knows. If it changed since the repository was opened, such as
//! by a [`fetch`](crate::fetch) with a depth, open the repository again before you push.
//!
//! # Git LFS
//!
//! `git-lfs` installs a `pre-push` hook, and that hook is what sends the content of LFS files: a
//! push without it leaves the remote with pointers to content that it does not have. To push from
//! such a repository, run `git lfs push <remote> <ref>` first, and if it succeeded, push with
//! [`Prepare::skip_hooks()`].
//!
//! # Remote-tracking refs
//!
//! For each update the remote accepted or already had, the remote-tracking ref that the remote's
//! fetch refspecs map it to is updated. The refs and their reflogs are written as git writes
//! them, with the committer and reflog settings that [`fetch`](crate::fetch) uses: the symbolic
//! refs leading to the remote-tracking ref, and `HEAD` if it leads to it, get a line too, also for
//! a value that does not change.
//!
//! # Differences from git
//!
//! Besides the refusals above, these cases have another result than in git 2.98:
//!
//! - A ref that matches a negative fetch refspec has no remote-tracking ref. git does not follow
//!   a negative refspec there in some cases, against its documentation.
//! - A fetch refspec with an empty destination (`refs/heads/main:`) is passed over like one without
//!   a destination, and the next one that matches applies. git updates no remote-tracking ref.
//! - `[remote ""]` is no remote. git counts it as one that pushes to its `url`, so that a push to
//!   that URL updates no remote-tracking refs if another remote has it, too.
//! - For a remote with a `pushurl` and no `url`, git also takes the name of the remote for a URL
//!   when it applies `pushInsteadOf` and `transfer.credentialsInUrl`. Here only the `pushurl`
//!   counts.
//! - After a server that answers with the "dumb" HTTP protocol, git goes on to the next push URL.
//!   Here the push stops.
//! - Where `HEAD` leads to an updated remote-tracking ref through another symbolic ref, git reads
//!   `HEAD` one level only and writes no reflog line for it, although its value changes. Here it
//!   gets the line, as in fetch. Where `HEAD` points to a symbolic remote-tracking ref, git writes
//!   its line with a zero previous value; here it has the previous value.
//! - Where an update reaches the point at which git checks the capabilities (see
//!   [`Prepare::atomic()`]) but none is sent, git from a shallow repository may still send a
//!   request with the shallow boundary alone, which changes nothing. Here nothing is sent then.
//! - The length of push options, given or configured, is checked before connecting, also where
//!   nothing is sent. git fails only when it writes them.
//! - With several push URLs, `http.*` settings that git fails on for one of them, also as the file
//!   they name cannot be used, stop the push before anything is sent, with [`Error::Configure`].
//!   git pushes to the URLs before it and fails at that one.
//! - Where git uses a curl with a default directory of certificates, as on Debian and Alpine,
//!   `http.sslCAInfo` without `http.sslCAPath` adds to the certificates of the system. Here it
//!   takes their place everywhere, as with the curl of macOS, Fedora and Arch. To trust both, set
//!   `http.<url>.sslCAInfo` for the one host that needs it, or use `http.sslCAPath`.
//! - A value of `http.extraHeader` or `credential.username` that is not UTF-8 is an
//!   [`Error::Configure`]. git sends the bytes as they are.
//! - The check of submodules is done before connecting. Where the remote cannot be reached, git
//!   fails to connect and this push fails the check.
//! - Where a submodule cannot be read, as for a broken object or ref other than one that leads to
//!   a missing object, git counts it as not needing a push. Here the push fails with
//!   [`Error::SubmoduleCheck`].
//! - A submodule whose path in the worktree's `.gitmodules` is absolute, or whose name is
//!   absolute where git takes the name for the path, fails the push with
//!   [`Error::SubmoduleCheck`]. git looks for its repository below the worktree, and runs `git
//!   rev-list` at the path as it is.
//! - Where the history of the superproject lacks a commit, also one that the remote-tracking refs
//!   reach and that git would not walk, the push fails with [`Error::SubmoduleCheck`]. git leaves
//!   out what it cannot read of the commits it does not check.
//! - Where a gitlink names an object of a submodule that is not a commit and the submodule is not
//!   checked out but has its repository in `.git/modules`, git fails. Here it is passed over, as
//!   any submodule that is not checked out.
//! - Where the check reaches a graft (`info/grafts` or `GIT_GRAFT_FILE`), or an object that the
//!   superproject or a submodule lacks and could fetch from a promisor remote, the push fails with
//!   [`Error::SubmoduleCheck`]. git applies the grafts, and fetches the object.

mod error;
mod objects;
mod pack;
mod report;
mod settings;
mod submodules;
mod tracking;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::protocol::transport::Protocol;
use gix::protocol::transport::client::blocking_io::Transport;
use gix::protocol::transport::client::{MessageKind, WriteMode};

pub use crate::connection::ConfigureClientFn;
use crate::connection::{
    self, Connection, Credentials, Purpose, SharedConfigureClientFn, Target, check_object_format,
};
use crate::hooks;
use crate::http_settings::Context;
use crate::ref_update::{Writer, is_ancestor, without_replacements};
use crate::remote_config::{self, Remotes};
use crate::shallow::Boundary;

pub use error::{Error, Failure};

/// What the value of the remote ref must be for an [`Update`] to be sent.
///
/// A deletion is only subject to the expected value of [`Expect::Exactly`] and
/// [`Expect::Absent`]; under [`Expect::FastForward`] and [`Expect::Force`] it is sent whatever the
/// remote's value is, even if the remote does not have the ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Create the ref if the remote does not have it; otherwise only send the update if it is a
    /// fast-forward from the remote's current value.
    FastForward,
    /// Send the update whatever the remote's current value is, even if the update is not a
    /// fast-forward, the ref is an existing tag, or the remote's value is not available locally.
    Force,
    /// Only send the update if the remote ref currently points to this object, and then send it as
    /// [`Expect::Force`] would. The object does not need to be available locally.
    ///
    /// With the null id, this is the same as [`Expect::Absent`].
    Exactly(gix::ObjectId),
    /// Only send the update if the remote does not have the ref. If the remote already has the
    /// new value, nothing is sent and the result is [`Status::UpToDate`].
    Absent,
}

/// One ref to update on the remote.
#[derive(Debug, Clone)]
pub struct Update {
    /// The new value of the remote ref, or `None` to delete it.
    pub local: Option<gix::ObjectId>,
    /// The full name of the ref on the remote, like `refs/heads/main`.
    pub remote_ref: gix::refs::FullName,
    /// The condition under which the update is sent.
    pub expect: Expect,
}

/// Why an update was not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejection {
    /// The update is not a fast-forward from the remote's current value.
    NonFastForward,
    /// The remote ref points to an object that is not available locally, so whether the update is
    /// a fast-forward cannot be determined. Fetching first resolves this.
    FetchFirst,
    /// The remote ref is a tag (below `refs/tags/`) that already exists. Tags are not moved
    /// unless forced, even when the update is a fast-forward.
    AlreadyExists,
    /// The remote's value or the new value is not a commit (or a tag pointing to one), so the
    /// update cannot be a fast-forward and needs to be forced.
    NeedsForce,
    /// The remote's value differs from what [`Expect`] required.
    Stale,
    /// The remote does not accept deleting refs: it does not advertise `delete-refs`.
    DeletesNotSupported,
    /// The push is atomic and another update was rejected before sending, so nothing was sent.
    AtomicPushFailed,
    /// The update was sent, but the remote reported no status for it, so whether it was applied
    /// is unknown.
    NotReported,
    /// The remote refused the update, with the reason it gave.
    Remote(String),
}

/// The result for one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// The remote ref now has the requested value.
    Ok,
    /// The remote ref already had the requested value, so the update was not sent.
    UpToDate,
    /// The remote ref was not changed, or for [`Rejection::NotReported`], may not have been.
    Rejected(Rejection),
    /// The update was to be sent, but the push to this URL failed, for the reason in
    /// [`Destination::error`]. If it failed while or after the request was sent, whether the
    /// remote applied the update is unknown.
    Failed,
}

/// The result of an [`Update`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RefOutcome {
    /// The full name of the ref on the remote.
    pub remote_ref: gix::refs::FullName,
    /// What happened to it.
    pub status: Status,
    /// Set if the status is [`Status::Ok`] or [`Status::UpToDate`] but updating the
    /// remote-tracking ref failed ([`Error::TrackingRef`]). The remote ref has the requested value
    /// either way.
    pub tracking_ref_error: Option<Arc<Error>>,
}

/// The result of a push to one URL.
#[derive(Clone)]
#[non_exhaustive]
pub struct Destination {
    /// The URL pushed to, after rewriting.
    pub url: BString,
    /// One entry per requested update, in the order they were added. Empty if the push to this
    /// URL failed before it was decided what to send.
    pub updates: Vec<RefOutcome>,
    /// Why the push to this URL failed, other than by the remote refusing updates.
    pub error: Option<Arc<Error>>,
}

impl std::fmt::Debug for Destination {
    /// Shows no user name, password and query of the URL.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Destination {
            url,
            updates,
            error,
        } = self;
        f.debug_struct("Destination")
            .field("url", &crate::redact::Url(url.as_ref()))
            .field("updates", updates)
            .field("error", error)
            .finish()
    }
}

/// The result of a push that failed for none of its URLs. A remote may have refused updates,
/// which their [`Status`] tells.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Outcome {
    /// One entry per push URL, in order. A push has at least one.
    pub destinations: Vec<Destination>,
}

/// Start configuring a push to the remote called `name` in the configuration of `repo`.
///
/// Like git, the push goes to every push URL of the remote, one after the other: each
/// `remote.<name>.pushurl`, or each `url` if there is none, after rewriting. See
/// [`Prepare::execute()`] for what happens when one of them fails, and the
/// [module documentation](self) for the settings that are read.
///
/// With several push URLs, updates with values that cannot be pushed ([`Error::Unsupported`]) are
/// refused before connecting, even if a remote already has the value, so that the push does not
/// stop after some of the URLs.
///
/// For a `gix::Remote`, pass its name; changes made to it in memory do not apply. If it has no
/// name, use [`prepare_url()`].
pub fn prepare<'repo>(repo: &'repo gix::Repository, name: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, To::Remote(name.to_owned()))
}

/// Start configuring a push to `url`, after rewriting.
///
/// Like git since 2.56, remote-tracking refs are updated if exactly one configured remote has the
/// URL among its push URLs. The URLs are compared as they are written, after rewriting, so pass
/// the URL as it was configured: the URL of a `gix::Remote` is normalized and may not match.
///
/// If `url` is also the name of a configured remote, git pushes to that remote. Here the push goes
/// to `url`, and no remote-tracking refs are updated.
pub fn prepare_url<'repo>(repo: &'repo gix::Repository, url: &BStr) -> Prepare<'repo> {
    Prepare::new(repo, To::Url(url.to_owned()))
}

/// What the caller asked to push to.
enum To {
    Remote(BString),
    Url(BString),
}

/// A push that is being configured. Run it with [`Prepare::execute()`].
pub struct Prepare<'repo> {
    repo: &'repo gix::Repository,
    to: To,
    updates: Vec<Update>,
    credentials: Credentials,
    configure_client: Option<Box<ConfigureClientFn>>,
    quiet: bool,
    atomic: bool,
    push_options: Vec<BString>,
    skip_hooks: bool,
    skip_tls_settings: bool,
    skip_proxy_settings: bool,
}

impl<'repo> Prepare<'repo> {
    fn new(repo: &'repo gix::Repository, to: To) -> Prepare<'repo> {
        Prepare {
            repo,
            to,
            updates: Vec::new(),
            credentials: Credentials::None,
            configure_client: None,
            quiet: false,
            atomic: false,
            push_options: Vec::new(),
            skip_hooks: false,
            skip_tls_settings: false,
            skip_proxy_settings: false,
        }
    }

    /// Add an update to send.
    pub fn update(mut self, update: Update) -> Self {
        self.updates.push(update);
        self
    }

    /// Use `authenticate` to obtain credentials when the remote asks for them.
    ///
    /// When the remote answers the initial request with 401, `authenticate` is called with
    /// [`Action::Get`](gix::credentials::helper::Action::Get), then with the outcome's `store()`
    /// action if the remote accepts the credentials, or its `erase()` action if it refuses them.
    /// Errors returned for `store()` and `erase()` are ignored, as git ignores failing credential
    /// helpers there.
    ///
    /// Credentials are only sent over https, and only to the host and port of the push URL (or
    /// from `http://host` to `https://host` on the same port or from port 80 to 443). When a
    /// redirect leads elsewhere and the remote asks for credentials there, `authenticate` is not
    /// called and the push fails with [`Error::Authentication`]; git would ask for credentials
    /// for the new location. To push there, change the remote's URL. The URL in the `Get`
    /// context is the one the credentials will be sent to, which differs from the push URL after
    /// a redirect. Where `credential.username` (or `credential.<url>.username`) applies to it, as
    /// git reads them when it asks for credentials, the context has that user name, also in its
    /// URL if it is not empty.
    ///
    /// With several push URLs, `authenticate` is called for each that asks for credentials, with
    /// that URL in the context. One that returns the same credentials for every URL sends them to
    /// all of these hosts.
    ///
    /// Without this or [`Prepare::with_credential_helpers()`], no credentials are sent and no
    /// credential helper is run. The last of the two calls applies.
    pub fn with_credentials(mut self, authenticate: gix::remote::AuthenticateFn<'static>) -> Self {
        self.credentials = Credentials::Callback(authenticate);
        self
    }

    /// Obtain credentials from the configured credential helpers (`credential.helper` and
    /// `credential.<url>.*`), as git does: they are selected, with `credential.username` and
    /// `credential.useHttpPath`, by git's rules for matching URLs, for the URL the credentials
    /// will be sent to, which is the new location after a redirect.
    ///
    /// Unlike git, the user is never prompted, neither on the terminal nor through an askpass
    /// program: if the helpers do not provide complete credentials, the push fails with
    /// [`Error::Authentication`]. See [`Prepare::with_credentials()`] for when helpers are run.
    pub fn with_credential_helpers(mut self) -> Self {
        self.credentials = Credentials::Helpers;
        self
    }

    /// Adjust the HTTP client before it is built.
    ///
    /// The client starts without a timeout for the whole request, since sending a pack may take
    /// arbitrarily long. `configure` runs after that default is applied, so it can set one.
    /// Without a timeout, a push to a server that stops responding does not return: set one
    /// (`builder.timeout(..)`) if that matters more than pushes that legitimately take long.
    ///
    /// Use the `reqwest` re-exported as [`crate::reqwest`].
    ///
    /// # Certificates
    ///
    /// git's settings of TLS (see [Settings of the HTTP
    /// client](crate::push#settings-of-the-http-client)) are applied before `configure`
    /// runs. **Certificates added here add to those of the settings, and nothing here takes those
    /// away**, so an application that decides itself which ones to trust also needs
    /// [`Prepare::skip_tls_settings()`]. So does one that chooses another TLS implementation here,
    /// as a client certificate of the settings does not fit it, and one that gives a configuration
    /// of the implementation, with which reqwest ignores all the settings. Turning the
    /// verification on again (`tls_danger_accept_invalid_certs(false)`) works here, but then the
    /// certificates of the system are trusted, as `http.sslCAInfo` is not read where verification
    /// is off.
    ///
    /// The settings also apply to a proxy over https that is added here: with
    /// `http.sslVerify=false`, **the proxy is not verified either**, and is sent its credentials.
    /// Use [`Prepare::skip_tls_settings()`] with such a proxy.
    ///
    /// # Proxies
    ///
    /// The client already has the proxy of [git's settings](crate::push#proxies). To set one here,
    /// use [`Prepare::skip_proxy_settings()`]: without it, that of the settings comes first.
    ///
    /// Redirects cannot be configured here, since gix sets the redirect policy after `configure`
    /// runs. Use git's `http.followRedirects` setting instead (also per URL, as
    /// `http.<url>.followRedirects`): by default only the first request
    /// is redirected, which is the unauthenticated request for the remote's refs. No redirect is
    /// followed if `protocol.allow` forbids it for a URL the remote chooses, as `user` does.
    ///
    /// With several push URLs, `configure` is called for each.
    ///
    /// Headers added here (with `default_headers`) are also sent after a redirect to another
    /// host: reqwest removes only `Authorization`, `Cookie`, `Proxy-Authorization` and
    /// `WWW-Authenticate` there. Do not put credentials in them.
    pub fn with_http_client(mut self, configure: Box<ConfigureClientFn>) -> Self {
        self.configure_client = Some(configure);
        self
    }

    /// Neither follow nor refuse the settings of git that say how the remote is verified and how
    /// the client identifies itself: `http.ssl*`, `http.pinnedPubkey` and the variables that take
    /// their place. The client then verifies as reqwest does by default, or as
    /// [`Prepare::with_http_client()`] says.
    ///
    /// Use this where the application decides which certificates to trust, such as only its own.
    /// Without it, those that git's settings name are trusted too, and `http.sslVerify=false` or
    /// `GIT_SSL_NO_VERIFY` turns verification off.
    pub fn skip_tls_settings(mut self, skip: bool) -> Self {
        self.skip_tls_settings = skip;
        self
    }

    /// Neither follow nor refuse git's settings of proxies, except for values on which git fails
    /// as it reads them. Off by default.
    ///
    /// The HTTP client then chooses the proxy by itself: what [`Prepare::with_http_client()`]
    /// sets, or what reqwest finds in variables like `https_proxy` and, with its feature
    /// `system-proxy`, in the settings of the system.
    ///
    /// Settings of TLS that are followed are then refused if any of these variables names a proxy
    /// over https, also if `no_proxy` has the host of the remote, as the client would use them for
    /// the proxy too.
    pub fn skip_proxy_settings(mut self, skip: bool) -> Self {
        self.skip_proxy_settings = skip;
        self
    }

    /// Ask the remote not to send progress messages.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Apply all updates or none.
    ///
    /// If the remote does not support atomic pushes and an update reaches the point where git
    /// checks that, [`Prepare::execute()`] fails before sending: one that is sent, or one rejected
    /// as [`Rejection::FetchFirst`], [`Rejection::NeedsForce`] or
    /// [`Rejection::DeletesNotSupported`], unless another is rejected as
    /// [`Rejection::NonFastForward`], [`Rejection::Stale`] or [`Rejection::AlreadyExists`].
    ///
    /// If an update is rejected before sending, nothing is sent and the other updates that would
    /// have been sent are rejected with [`Rejection::AtomicPushFailed`].
    pub fn atomic(mut self, atomic: bool) -> Self {
        self.atomic = atomic;
        self
    }

    /// Send `options` to the remote, where hooks can read them.
    ///
    /// Options must not contain newlines nor be longer than 65516 bytes. If there are options and
    /// the remote does not accept them, [`Prepare::execute()`] fails before sending where git
    /// checks that: if an update is sent, or rejected as [`Rejection::FetchFirst`],
    /// [`Rejection::NeedsForce`] or [`Rejection::DeletesNotSupported`], unless an atomic push
    /// stopped before (see [`Prepare::atomic()`]).
    ///
    /// Without options given here, those of `push.pushOption` are sent, as git sends them without
    /// `--push-option`. To send none, remove that setting with `config_snapshot_mut()`.
    pub fn push_options(mut self, options: impl IntoIterator<Item = impl Into<BString>>) -> Self {
        self.push_options = options.into_iter().map(Into::into).collect();
        self
    }

    /// Push without running the `pre-push` and `reference-transaction` hooks instead of failing if
    /// there is one. The settings of hooks are not read then.
    ///
    /// Unlike `git push --no-verify`, which skips `pre-push` only, this also passes over the
    /// `reference-transaction` hook, which git runs when it updates remote-tracking refs, as
    /// [`fetch`](crate::fetch) does.
    ///
    /// The hook may be what checks a push, or what sends the content of
    /// [Git LFS](crate::push#git-lfs) files.
    pub fn skip_hooks(mut self, skip: bool) -> Self {
        self.skip_hooks = skip;
        self
    }

    /// Connect to each push URL in turn and send the updates.
    ///
    /// Updates a remote refuses are reported in [`Outcome`]. If the push to any URL fails in
    /// another way (connection, authentication, protocol, local repository errors), so that the
    /// result of an update may be unknown, [`Failure`] is returned, with the results of every URL.
    ///
    /// As in git, a failure before the remote's refs were received stops the push: the URLs after
    /// it are not tried ([`Failure::not_tried`]), and what was pushed before remains. After later
    /// failures and refused updates, the push continues with the next URL. (git also continues
    /// after a server that answers with the "dumb" HTTP protocol.)
    ///
    /// Remote-tracking refs are updated after each URL, for the updates that are [`Status::Ok`] or
    /// [`Status::UpToDate`], also if sending others failed.
    pub fn execute(
        self,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        let Prepare {
            repo,
            to,
            updates,
            credentials,
            configure_client,
            quiet,
            atomic,
            push_options,
            skip_hooks,
            skip_tls_settings,
            skip_proxy_settings,
        } = self;
        let interrupted = || should_interrupt.load(Ordering::Relaxed);
        let updates = validate(repo, updates, &push_options).map_err(Failure::before_connecting)?;
        let Plan {
            targets,
            tracking,
            writer,
            signing,
            configured_options,
            submodules,
        } = plan(
            repo,
            &to,
            &updates,
            skip_hooks,
            skip_tls_settings,
            skip_proxy_settings,
        )
        .map_err(Failure::before_connecting)?;
        let push_options = if push_options.is_empty() {
            check_push_options(&configured_options)
                .map_err(|reason| Failure::before_connecting(Error::Configure(reason.into())))?;
            configured_options
        } else {
            push_options
        };
        if interrupted() {
            return Err(Failure::before_connecting(Error::Interrupted));
        }
        check_submodules(repo, &to, &updates, submodules, should_interrupt)
            .map_err(Failure::before_connecting)?;

        let mut credentials = credentials;
        let configure_client = configure_client.map(|configure| Arc::new(Mutex::new(configure)));
        let push = Push {
            repo,
            updates: &updates,
            tracking: tracking.as_ref(),
            writer: writer.as_ref(),
            options: Options {
                quiet,
                atomic,
                push_options: &push_options,
                signing,
            },
        };
        let mut destinations = Vec::with_capacity(targets.len());
        let mut not_tried = Vec::new();
        let mut error: Option<Arc<Error>> = None;
        let mut targets = targets.into_iter();
        for target in targets.by_ref() {
            if !destinations.is_empty() && interrupted() {
                error.get_or_insert_with(|| Arc::new(Error::Interrupted));
                not_tried.push(target.written);
                break;
            }
            let (destination, next) = push.to(
                target,
                &mut credentials,
                configure_client.clone(),
                progress,
                should_interrupt,
            );
            if error.is_none() {
                error.clone_from(&destination.error);
            }
            destinations.push(destination);
            if next == Next::Stop {
                break;
            }
        }
        not_tried.extend(targets.map(|target| target.written));
        match error {
            Some(error) => Err(Failure {
                error,
                destinations,
                not_tried,
            }),
            None => Ok(Outcome { destinations }),
        }
    }
}

/// Where a push goes.
struct Plan<'repo> {
    targets: Vec<Target>,
    /// The remote whose remote-tracking refs are updated.
    tracking: Option<remote_config::Remote>,
    /// What writes the remote-tracking refs, if an update has one.
    writer: Option<Writer<'repo>>,
    signing: settings::Signing,
    /// The options of `push.pushOption`.
    configured_options: Vec<BString>,
    /// What `push.recurseSubmodules` and `submodule.recurse` ask for.
    submodules: submodules::Mode,
}

/// Find where to push to, and fail for everything that can be known before connecting.
fn plan<'repo>(
    repo: &'repo gix::Repository,
    to: &To,
    updates: &[Update],
    skip_hooks: bool,
    skip_tls_settings: bool,
    skip_proxy_settings: bool,
) -> Result<Plan<'repo>, Error> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    connection::check_repository(repo, config)?;
    let remotes = Remotes::from_config(config, repo.object_hash()).map_err(Error::Unsupported)?;
    let signing = settings::signing(config).map_err(Error::boxed(Error::Configure))?;
    let configured_options =
        settings::push_options(config).map_err(Error::boxed(Error::Configure))?;
    let submodules = submodules::mode(config).map_err(Error::boxed(Error::Configure))?;
    if submodules == submodules::Mode::Only {
        return Err(Error::Unsupported(
            "push.recurseSubmodules=only, with which git pushes the submodules and not the given \
             updates"
                .into(),
        ));
    }

    // git also takes a URL for the name of a remote, as it is given.
    let remote = remotes.find(match to {
        To::Remote(name) => name.as_bstr(),
        To::Url(url) => url.as_bstr(),
    });
    let (urls, fetch_urls, tracking) = match to {
        To::Remote(name) => {
            let name = name.as_bstr();
            let shown = remote_config::shown(name);
            if remote_config::is_group(config, name).map_err(Error::Unsupported)? {
                return Err(Error::Unsupported(format!(
                    "the group of remotes {shown} (remotes.{shown})"
                )));
            }
            let remote = remotes.find(name).ok_or(Error::RemoteNotFound)?;
            if remote.vcs {
                return Err(Error::Unsupported(format!("remote.{shown}.vcs")));
            }
            if remote.mirror {
                return Err(Error::Unsupported(format!(
                    "remote.{shown}.mirror, with which git refuses to push given refs"
                )));
            }
            (
                remotes.push_urls(remote),
                remotes.fetch_urls(remote),
                Some(remote),
            )
        }
        To::Url(url) => {
            let url = url.as_bstr();
            let push_url = remotes.push_url_of(url);
            let tracking = if is_remote_name(repo, &remotes, url) {
                None
            } else {
                remotes.only_remote_pushing_to(push_url.as_bstr())
            };
            (vec![push_url], vec![remotes.instead_of(url)], tracking)
        }
    };
    if urls.is_empty() {
        return Err(Error::NoPushUrl);
    }
    remote_config::check_credentials_in_urls(config, &fetch_urls).map_err(Error::Unsupported)?;
    let several = urls.len() > 1;
    let context = Context {
        base: repo.workdir(),
        skip_tls: skip_tls_settings,
        skip_proxy: skip_proxy_settings,
        remote,
    };
    let targets = urls
        .into_iter()
        .map(|url| connection::target(Purpose::Push, config, url, &context))
        .collect::<Result<Vec<_>, _>>()?;

    for new in updates.iter().filter_map(|update| update.local) {
        if !repo.has_object(new) {
            return Err(Error::LocalObjectMissing(new));
        }
    }
    if several {
        // With one URL, values are checked only where they are sent: one that the remote already
        // has, or that needs to be forced, has a result without sending.
        let stored = without_replacements(repo);
        for new in updates.iter().filter_map(|update| update.local) {
            commit_to_push(&stored, new)?;
        }
    }
    // git runs the hook once for each URL, after it received the remote's refs, also if there is
    // nothing to send.
    if !skip_hooks && hooks::exists(repo, "pre-push").map_err(Error::Unsupported)? {
        return Err(Error::Unsupported(
            "a pre-push hook, which is not run".into(),
        ));
    }
    let writer = tracking_writer(repo, tracking, updates, skip_hooks)?;
    Ok(Plan {
        targets,
        tracking: tracking.cloned(),
        writer,
        signing,
        configured_options,
        submodules,
    })
}

/// git's check of the submodules of the commits to send, for `check` and `on-demand`, which a
/// repository without a worktree does not do.
fn check_submodules(
    repo: &gix::Repository,
    to: &To,
    updates: &[Update],
    mode: submodules::Mode,
    should_interrupt: &AtomicBool,
) -> Result<(), Error> {
    if !matches!(mode, submodules::Mode::Check | submodules::Mode::OnDemand)
        || repo.workdir().is_none()
    {
        return Ok(());
    }
    // git takes the name of the remote, or the URL as given, for the remote-tracking refs.
    let remote = match to {
        To::Remote(name) => name.as_bstr(),
        To::Url(url) => url.as_bstr(),
    };
    let new_values = updates.iter().filter_map(|update| update.local);
    let paths = submodules::unpushed(repo, remote, new_values, should_interrupt)?;
    if paths.is_empty() {
        return Ok(());
    }
    Err(match mode {
        submodules::Mode::Check => Error::UnpushedSubmodules(paths),
        _ => Error::Unsupported(
            "push.recurseSubmodules=on-demand (or submodule.recurse), with which git runs git push \
             in submodules whose commits no remote has"
                .into(),
        ),
    })
}

/// What writes the remote-tracking refs of `updates`, if any has one. Fails for what keeps them
/// from being written as git writes them, so that this is known before anything is sent.
fn tracking_writer<'repo>(
    repo: &'repo gix::Repository,
    tracking: Option<&remote_config::Remote>,
    updates: &[Update],
    skip_hooks: bool,
) -> Result<Option<Writer<'repo>>, Error> {
    let tracked: Vec<(BString, Option<gix::ObjectId>)> = tracking
        .map(|remote| {
            updates
                .iter()
                .filter_map(|update| {
                    let name = remote.tracking_ref(update.remote_ref.as_bstr())?;
                    Some((name, update.local))
                })
                .collect()
        })
        .unwrap_or_default();
    if tracked.is_empty() {
        return Ok(None);
    }
    crate::git_config::check_shared_repository(&repo.config_snapshot())
        .map_err(Error::Unsupported)?;
    // git runs the hook when it writes the remote-tracking refs, after the remote has changed.
    if !skip_hooks && hooks::exists(repo, "reference-transaction").map_err(Error::Unsupported)? {
        return Err(Error::Unsupported(
            "a reference-transaction hook, which is not run".into(),
        ));
    }
    let writer = Writer::new(repo).map_err(Error::Unsupported)?;
    if let Some(reason) = writer.committer_error() {
        // Any update may be accepted, so each one counts.
        let head = tracking::head_branch(repo);
        if tracked
            .iter()
            .any(|(name, new)| tracking::logs(repo, &writer, head.as_ref(), name.as_bstr(), *new))
        {
            return Err(Error::Unsupported(reason.to_owned()));
        }
    }
    Ok(Some(writer))
}

/// Check the options of `push.pushOption` where they are sent, as git checks them.
fn check_push_options(options: &[BString]) -> Result<(), String> {
    for option in options {
        if option.contains(&b'\n') {
            return Err(format!(
                "the push option {option:?} of push.pushOption contains a newline"
            ));
        }
        if option.len() > MAX_PACKET_DATA {
            return Err(format!(
                "a push option of push.pushOption is longer than {MAX_PACKET_DATA} bytes"
            ));
        }
    }
    Ok(())
}

/// Whether git would take `url` for the name of a remote: one in the configuration, or a file of
/// the older formats below `.git`.
fn is_remote_name(repo: &gix::Repository, remotes: &Remotes, url: &BStr) -> bool {
    if remotes.find(url).is_some() {
        return true;
    }
    let is_separator = |byte: &u8| *byte == b'/' || (cfg!(windows) && *byte == b'\\');
    if url.is_empty() || url == "." || url == ".." || url.iter().any(is_separator) {
        return false;
    }
    let Ok(name) = gix::path::from_bstr(url) else {
        return false;
    };
    ["remotes", "branches"]
        .iter()
        .any(|dir| repo.common_dir().join(dir).join(&name).exists())
}

/// Whether the push goes on to the next URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Continue,
    Stop,
}

/// What is pushed to each URL.
struct Push<'a> {
    repo: &'a gix::Repository,
    updates: &'a [Update],
    tracking: Option<&'a remote_config::Remote>,
    writer: Option<&'a Writer<'a>>,
    options: Options<'a>,
}

/// What to do with each update at one URL.
struct Decision {
    refs: Vec<AdvertisedRef>,
    /// The value of each ref on the remote.
    olds: Vec<Option<gix::ObjectId>>,
    /// The status of each update that has one without sending it.
    statuses: Vec<Option<Status>>,
    /// The updates in the order in which git sends them and writes their remote-tracking refs.
    order: Vec<usize>,
    /// Whether git would reach `send_pack()`, where it checks the capabilities the push needs.
    checks_capabilities: bool,
}

impl Push<'_> {
    /// Push to `target` and update the remote-tracking refs.
    fn to(
        &self,
        target: Target,
        credentials: &mut Credentials,
        configure_client: Option<SharedConfigureClientFn>,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> (Destination, Next) {
        let url = target.written.clone();
        let failed = |url, error| Destination {
            url,
            updates: Vec::new(),
            error: Some(Arc::new(error)),
        };
        let connection = match connection::connect(
            Purpose::Push,
            Protocol::V1,
            target,
            self.repo,
            credentials,
            configure_client,
            progress,
        ) {
            Ok(connection) => connection,
            Err(error) => return (failed(url, error.into()), Next::Stop),
        };
        let decision = match self.decide(&connection) {
            Ok(decision) => decision,
            Err(error) => return (failed(url, error), Next::Continue),
        };
        let (statuses, error) = self.send(connection, &decision, progress, should_interrupt);
        let destination = Destination {
            url,
            updates: self.update_tracking_refs(&decision.order, statuses),
            error: error.map(Arc::new),
        };
        (destination, Next::Continue)
    }

    /// Decide for each update whether to send it.
    fn decide(&self, connection: &Connection) -> Result<Decision, Error> {
        if connection.handshake.server_protocol_version == Protocol::V2 {
            return Err(Error::Protocol(
                "the remote answered receive-pack with protocol v2, which defines no push".into(),
            ));
        }
        let capabilities = &connection.handshake.capabilities;
        check_object_format(self.repo.object_hash(), capabilities)?;
        let refs = advertised_refs(connection.handshake.refs.as_deref().unwrap_or_default());
        let delete_refs = capabilities.contains("delete-refs");
        let olds: Vec<Option<gix::ObjectId>> = self
            .updates
            .iter()
            .map(|update| {
                refs.iter()
                    .find(|r| r.name.as_bstr() == update.remote_ref.as_bstr())
                    .map(|r| r.target)
            })
            .collect();
        let mut statuses = Vec::with_capacity(self.updates.len());
        for (update, old) in self.updates.iter().zip(&olds) {
            statuses.push(decide(self.repo, update, *old, delete_refs)?);
        }
        let checks_capabilities = reaches_send_pack(&statuses, self.options.atomic);
        if self.options.atomic
            && statuses
                .iter()
                .any(|status| matches!(status, Some(Status::Rejected(_))))
        {
            for status in statuses.iter_mut().filter(|status| status.is_none()) {
                *status = Some(Status::Rejected(Rejection::AtomicPushFailed));
            }
        }

        // Like git, commands are sent, and remote-tracking refs written, for the refs the remote
        // advertised in the order it advertised them, then for new refs in the order given.
        let mut order: Vec<usize> = (0..self.updates.len()).collect();
        order.sort_by_key(|&index| {
            refs.iter()
                .position(|r| r.name.as_bstr() == self.updates[index].remote_ref.as_bstr())
                .map_or((1, index), |position| (0, position))
        });
        Ok(Decision {
            refs,
            olds,
            statuses,
            order,
            checks_capabilities,
        })
    }

    /// Send the updates that have no status yet. Returns the status of every update, and why
    /// sending failed, if it did.
    fn send(
        &self,
        connection: Connection,
        decision: &Decision,
        progress: &mut dyn gix::DynNestedProgress,
        should_interrupt: &AtomicBool,
    ) -> (Vec<Status>, Option<Error>) {
        let commands: Vec<Command<'_>> = decision
            .order
            .iter()
            .filter(|&&index| decision.statuses[index].is_none())
            .map(|&index| Command {
                old: decision.olds[index],
                new: self.updates[index].local,
                remote_ref: &self.updates[index].remote_ref,
            })
            .collect();
        let checked = if decision.checks_capabilities {
            check_capabilities(
                &connection.handshake.capabilities,
                &self.options,
                !commands.is_empty(),
            )
        } else {
            Ok(())
        };
        let (reported, error) = if let Err(error) = checked {
            (Vec::new(), Some(error))
        } else if commands.is_empty() {
            (Vec::new(), None)
        } else {
            match send(
                self.repo,
                connection,
                &decision.refs,
                &commands,
                &self.options,
                progress,
                should_interrupt,
            ) {
                Ok(report) => (report.refs, report.unpack.err().map(Error::RemoteUnpack)),
                Err(error) => (Vec::new(), Some(error)),
            }
        };
        let statuses = decision
            .statuses
            .iter()
            .zip(self.updates)
            .map(|(status, update)| match status {
                Some(status) => status.clone(),
                None => match reported_status(&reported, &update.remote_ref) {
                    Some(status) => status,
                    None if error.is_some() => Status::Failed,
                    None => Status::Rejected(Rejection::NotReported),
                },
            })
            .collect();
        (statuses, error)
    }

    /// Update the remote-tracking refs of the updates the remote has, in `order`.
    fn update_tracking_refs(&self, order: &[usize], statuses: Vec<Status>) -> Vec<RefOutcome> {
        let mut outcomes: Vec<RefOutcome> = self
            .updates
            .iter()
            .zip(statuses)
            .map(|(update, status)| RefOutcome {
                remote_ref: update.remote_ref.clone(),
                status,
                tracking_ref_error: None,
            })
            .collect();
        for &index in order {
            let outcome = &mut outcomes[index];
            if !matches!(outcome.status, Status::Ok | Status::UpToDate) {
                continue;
            }
            let (Some(name), Some(writer)) = (
                self.tracking
                    .and_then(|remote| remote.tracking_ref(outcome.remote_ref.as_bstr())),
                self.writer,
            ) else {
                continue;
            };
            outcome.tracking_ref_error = match self.updates[index].local {
                Some(new) => tracking::update(self.repo, writer, name.as_bstr(), new),
                None => tracking::delete(self.repo, writer, name.as_bstr()),
            }
            .err()
            .map(Arc::new);
        }
        outcomes
    }
}

/// The largest payload of a packet line, which bounds the length of a push option.
const MAX_PACKET_DATA: usize = 65516;

/// Check the updates and push options before connecting, and normalize the expectations.
fn validate(
    repo: &gix::Repository,
    updates: Vec<Update>,
    push_options: &[BString],
) -> Result<Vec<Update>, Error> {
    if updates.is_empty() {
        return Err(Error::InvalidUpdate(
            "a push needs at least one update".into(),
        ));
    }
    let mut names = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(updates.len());
    for mut update in updates {
        if !update.remote_ref.as_bstr().starts_with(b"refs/") {
            return Err(Error::InvalidRefName(update.remote_ref));
        }
        if !names.insert(update.remote_ref.clone()) {
            return Err(Error::InvalidUpdate(format!(
                "more than one update for {}",
                update.remote_ref.as_bstr()
            )));
        }
        update.expect = match update.expect {
            Expect::Exactly(expected) if expected.kind() != repo.object_hash() => {
                return Err(Error::InvalidUpdate(format!(
                    "the expected value {expected} is not a {} object id",
                    repo.object_hash()
                )));
            }
            // Like git's `--force-with-lease=<ref>:<null id>`.
            Expect::Exactly(expected) if expected.is_null() => Expect::Absent,
            expect => expect,
        };
        out.push(update);
    }
    for option in push_options {
        if option.contains(&b'\n') {
            return Err(Error::InvalidUpdate(format!(
                "the push option {option:?} contains a newline"
            )));
        }
        if option.len() > MAX_PACKET_DATA {
            return Err(Error::InvalidUpdate(format!(
                "a push option is longer than {MAX_PACKET_DATA} bytes"
            )));
        }
    }
    Ok(out)
}

/// Decide what to do with `update` given the remote's value `old`: `None` to send it, or the
/// status it gets without sending.
///
/// The checks and their order follow git's `set_ref_status_for_push()` and `send_pack()`.
fn decide(
    repo: &gix::Repository,
    update: &Update,
    old: Option<gix::ObjectId>,
    delete_refs: bool,
) -> Result<Option<Status>, Error> {
    let rejected = |reason| Ok(Some(Status::Rejected(reason)));
    let stale = match &update.expect {
        Expect::Absent => old.is_some(),
        Expect::Exactly(expected) => old != Some(*expected),
        Expect::FastForward | Expect::Force => false,
    };
    let Some(new) = update.local else {
        // Deletions are only subject to the lease, then to whether the remote accepts them, as
        // in git over HTTP.
        if stale {
            return rejected(Rejection::Stale);
        }
        if !delete_refs {
            return rejected(Rejection::DeletesNotSupported);
        }
        return Ok(None);
    };
    if old == Some(new) {
        return Ok(Some(Status::UpToDate));
    }
    if stale {
        return rejected(Rejection::Stale);
    }
    // A forced update, or one whose expected value matched, skips the remaining checks.
    if matches!(update.expect, Expect::Force | Expect::Exactly(_)) {
        return Ok(None);
    }
    let Some(old) = old else {
        return Ok(None);
    };
    if update.remote_ref.as_bstr().starts_with(b"refs/tags/") {
        return rejected(Rejection::AlreadyExists);
    }
    if !repo.has_object(old) {
        return rejected(Rejection::FetchFirst);
    }
    let (Some(old_commit), Some(new_commit)) = (
        objects::peel_to_commit(repo, old)?,
        objects::peel_to_commit(repo, new)?,
    ) else {
        return rejected(Rejection::NeedsForce);
    };
    // What is sent goes by the boundary that gix knows too.
    let boundary = Boundary::known_to_gix(repo).map_err(Error::Objects)?;
    if !is_ancestor(repo, &boundary, old_commit, new_commit).map_err(Error::Objects)? {
        return rejected(Rejection::NonFastForward);
    }
    Ok(None)
}

/// The status the remote reported for `remote_ref`.
///
/// As in git, the last status for a ref counts.
fn reported_status(
    reported: &[(BString, Result<(), String>)],
    remote_ref: &gix::refs::FullName,
) -> Option<Status> {
    let (_, result) = reported
        .iter()
        .rev()
        .find(|(name, _)| name.as_bstr() == remote_ref.as_bstr())?;
    Some(match result {
        Ok(()) => Status::Ok,
        Err(reason) => Status::Rejected(Rejection::Remote(reason.clone())),
    })
}

/// An update command to send.
struct Command<'a> {
    old: Option<gix::ObjectId>,
    new: Option<gix::ObjectId>,
    remote_ref: &'a gix::refs::FullName,
}

/// What the user configured for the request.
struct Options<'a> {
    quiet: bool,
    atomic: bool,
    push_options: &'a [BString],
    signing: settings::Signing,
}

/// Whether git over HTTP would reach `send_pack()` given the statuses of the updates, before an
/// atomic push marks the others as failed.
///
/// git's remote helper leaves out the updates that are up to date or rejected as not
/// fast-forward, stale or already existing, and calls `send_pack()` if any other is left, also one
/// that is rejected there. An atomic push stops before if one is rejected in that way.
fn reaches_send_pack(statuses: &[Option<Status>], atomic: bool) -> bool {
    let left_out = |status: &Option<Status>| {
        matches!(
            status,
            Some(Status::Rejected(
                Rejection::NonFastForward | Rejection::Stale | Rejection::AlreadyExists
            ))
        )
    };
    if atomic && statuses.iter().any(left_out) {
        return false;
    }
    statuses
        .iter()
        .any(|status| !left_out(status) && !matches!(status, Some(Status::UpToDate)))
}

/// Check that the remote supports what the push needs, in the order of git's `send_pack()`.
/// `sends` tells whether there are commands to send: only then would git sign the push.
fn check_capabilities(
    capabilities: &gix::protocol::transport::client::Capabilities,
    options: &Options<'_>,
    sends: bool,
) -> Result<(), Error> {
    use settings::Signing;
    let asks_for_signature = capabilities.contains("push-cert");
    if options.signing == Signing::Always && !asks_for_signature {
        return Err(Error::MissingCapability("push-cert"));
    }
    if options.atomic && !capabilities.contains("atomic") {
        return Err(Error::MissingCapability("atomic"));
    }
    if !options.push_options.is_empty() && !capabilities.contains("push-options") {
        return Err(Error::MissingCapability("push-options"));
    }
    if sends && asks_for_signature && options.signing != Signing::Never {
        return Err(Error::Unsupported(
            "a signed push (push.gpgSign), which needs a program such as gpg to sign".into(),
        ));
    }
    Ok(())
}

/// Send `commands`, with the pack and push options they need, and read the remote's report.
fn send(
    repo: &gix::Repository,
    connection: Connection,
    refs: &[AdvertisedRef],
    commands: &[Command<'_>],
    options: &Options<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<report::Report, Error> {
    let Connection {
        mut transport,
        handshake,
    } = connection;
    let advertised = handshake.refs.unwrap_or_default();
    let capabilities = handshake.capabilities;
    let report_status = if capabilities.contains("report-status-v2") {
        "report-status-v2"
    } else if capabilities.contains("report-status") {
        "report-status"
    } else {
        return Err(Error::MissingCapability("report-status"));
    };
    let side_band = capabilities.contains("side-band-64k");
    let ofs_delta = capabilities.contains("ofs-delta");
    let mut requested = vec![report_status.to_owned()];
    if side_band {
        requested.push("side-band-64k".into());
    }
    if ofs_delta {
        requested.push("ofs-delta".into());
    }
    if options.quiet && capabilities.contains("quiet") {
        requested.push("quiet".into());
    }
    if options.atomic {
        requested.push("atomic".into());
    }
    if !options.push_options.is_empty() {
        requested.push("push-options".into());
    }
    if capabilities.contains("object-format") {
        requested.push(format!("object-format={}", repo.object_hash()));
    }
    requested.push(format!("agent=gitperoxide/{}", env!("CARGO_PKG_VERSION")));

    // The remote reads a pack unless every command is a deletion.
    let needs_pack = commands.iter().any(|command| command.new.is_some());
    let to_send = if needs_pack {
        let haves: Vec<gix::ObjectId> = refs
            .iter()
            .flat_map(|r| std::iter::once(r.target).chain(r.peeled))
            .chain(advertised_alternates(&advertised))
            .filter(|id| repo.has_object(*id))
            .collect();
        let stored = without_replacements(repo);
        let mut to_send = Vec::new();
        let mut tips = Vec::new();
        for new in commands.iter().filter_map(|command| command.new) {
            let (tags, commit) = commit_to_push(&stored, new)?;
            for tag in tags {
                if !to_send.contains(&tag) {
                    to_send.push(tag);
                }
            }
            tips.push(commit);
        }
        to_send.extend(objects::to_send(&stored, &tips, &haves, should_interrupt)?);
        to_send
    } else {
        Vec::new()
    };

    if should_interrupt.load(Ordering::Relaxed) {
        return Err(Error::Interrupted);
    }

    let null = gix::ObjectId::null(repo.object_hash());
    let shallow = shallow_commits(repo)?;
    let mut writer = transport
        .request(WriteMode::Binary, MessageKind::Flush, false)
        .map_err(|err| Error::Transport(crate::redact::error(err)))?;
    // Like git, the shallow boundary goes first, so that the remote can tell whether it has the
    // history the pack leaves out.
    for id in shallow {
        use std::io::Write;
        writer
            .write_all(format!("shallow {id}\n").as_bytes())
            .map_err(Error::Io)?;
    }
    for (index, command) in commands.iter().enumerate() {
        use std::io::Write;
        let mut line = BString::from(format!(
            "{} {} {}",
            command.old.unwrap_or(null),
            command.new.unwrap_or(null),
            command.remote_ref.as_bstr()
        ));
        if index == 0 {
            line.push(0);
            line.extend_from_slice(requested.join(" ").as_bytes());
        }
        writer.write_all(&line).map_err(Error::Io)?;
    }
    writer
        .write_message(MessageKind::Flush)
        .map_err(Error::Io)?;
    let (mut body, mut response) = writer.into_parts();
    if !options.push_options.is_empty() {
        // Written as packet lines directly: gix's packet line writer cannot write an empty line.
        for option in options.push_options {
            body.write_all(format!("{:04x}", option.len() + 4).as_bytes())
                .map_err(Error::Io)?;
            body.write_all(option).map_err(Error::Io)?;
        }
        body.write_all(b"0000").map_err(Error::Io)?;
    }
    if needs_pack {
        pack::write(
            repo,
            to_send,
            ofs_delta,
            &mut body,
            progress,
            should_interrupt,
        )?;
    }
    drop(body);

    let report = report::read(&mut response, side_band, progress).map_err(|err| match err {
        // The remote asked for credentials only now; the handshake is the only place where gix
        // obtains them.
        Error::Io(err) if requires_authentication(&err) => {
            Error::Authentication(crate::redact::error(err))
        }
        Error::Io(err) => Error::Io(crate::redact::io(err)),
        err => err,
    })?;
    drop(response);
    Ok(report)
}

/// The commits at the shallow boundary of `repo`, in the order and without the repetitions of
/// git's list of grafts.
fn shallow_commits(repo: &gix::Repository) -> Result<Vec<gix::ObjectId>, Error> {
    let Some(commits) = repo
        .shallow_commits()
        .map_err(|err| Error::Objects(err.into()))?
    else {
        return Ok(Vec::new());
    };
    let mut commits: Vec<gix::ObjectId> = commits.iter().copied().collect();
    commits.sort();
    commits.dedup();
    Ok(commits)
}

/// The commit `new` leads to, and the tags on the way.
fn commit_to_push(
    stored: &gix::Repository,
    new: gix::ObjectId,
) -> Result<(Vec<gix::ObjectId>, gix::ObjectId), Error> {
    let (tags, commit) = objects::tag_chain(stored, new)?;
    let commit = commit.ok_or_else(|| {
        Error::Unsupported(
            "pushing an object that is neither a commit nor a tag pointing to one".into(),
        )
    })?;
    Ok((tags, commit))
}

/// Whether `err` comes from a 401 answer, which gix-transport reports as `PermissionDenied`,
/// possibly wrapped in other I/O errors.
fn requires_authentication(err: &std::io::Error) -> bool {
    use gix::protocol::transport::client::AuthenticationRequired;
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(err) = next {
        if err.is::<AuthenticationRequired>() {
            return true;
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::PermissionDenied {
                return true;
            }
            if let Some(inner) = io.get_ref() {
                next = Some(inner);
                continue;
            }
        }
        next = err.source();
    }
    false
}

struct AdvertisedRef {
    name: BString,
    target: gix::ObjectId,
    peeled: Option<gix::ObjectId>,
}

/// The refs the remote advertised, without `.have` lines (objects from the remote's alternates).
fn advertised_refs(refs: &[gix::protocol::handshake::Ref]) -> Vec<AdvertisedRef> {
    use gix::protocol::handshake::Ref;
    refs.iter()
        .filter_map(|r| match r {
            Ref::Peeled {
                full_ref_name,
                tag,
                object,
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: *tag,
                peeled: Some(*object),
            }),
            Ref::Direct {
                full_ref_name,
                object,
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: *object,
                peeled: None,
            }),
            Ref::Symbolic {
                full_ref_name,
                object,
                tag,
                ..
            } => Some(AdvertisedRef {
                name: full_ref_name.clone(),
                target: tag.unwrap_or(*object),
                peeled: tag.map(|_| *object),
            }),
            Ref::Unborn { .. } => None,
        })
        .filter(|r| r.name != ".have")
        .collect()
}

/// Objects the remote has through its alternates, advertised as `.have` lines.
fn advertised_alternates(
    refs: &[gix::protocol::handshake::Ref],
) -> impl Iterator<Item = gix::ObjectId> + '_ {
    use gix::protocol::handshake::Ref;
    refs.iter().filter_map(|r| match r {
        Ref::Direct {
            full_ref_name,
            object,
        } if full_ref_name == ".have" => Some(*object),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_pack_is_reached_as_over_git_http() {
        let rejected = |rejection| Some(Status::Rejected(rejection));
        let cases: [(&[Option<Status>], bool, bool); 9] = [
            (&[Some(Status::UpToDate)], false, false),
            (&[None], false, true),
            (&[rejected(Rejection::NonFastForward)], false, false),
            (&[rejected(Rejection::Stale)], false, false),
            (&[rejected(Rejection::AlreadyExists)], false, false),
            (&[rejected(Rejection::FetchFirst)], false, true),
            (&[rejected(Rejection::NeedsForce)], false, true),
            (&[rejected(Rejection::DeletesNotSupported)], false, true),
            (&[rejected(Rejection::NonFastForward), None], false, true),
        ];
        for (statuses, atomic, expected) in cases {
            assert_eq!(
                reaches_send_pack(statuses, atomic),
                expected,
                "{statuses:?}"
            );
        }
        // An atomic push stops before, also with others that would reach it.
        let stopped = [
            rejected(Rejection::NonFastForward),
            rejected(Rejection::FetchFirst),
            None,
        ];
        assert!(!reaches_send_pack(&stopped, true));
        assert!(reaches_send_pack(
            &[rejected(Rejection::FetchFirst), None],
            true
        ));
    }

    #[test]
    fn capabilities_are_checked_in_the_order_of_git() {
        use settings::Signing;
        let capabilities = |list: &str| {
            gix::protocol::transport::client::Capabilities::from_bytes(
                format!("\0{list}").as_bytes(),
            )
            .expect("valid capabilities")
            .0
        };
        fn options(atomic: bool, push_options: &[BString], signing: Signing) -> Options<'_> {
            Options {
                quiet: false,
                atomic,
                push_options,
                signing,
            }
        }
        let a = [BString::from("a")];
        let option = &a[..];
        let error = |caps: &str, options: &Options<'_>, sends| {
            check_capabilities(&capabilities(caps), options, sends)
                .err()
                .map(|error| error.to_string())
        };
        let missing = |name| Some(Error::MissingCapability(name).to_string());
        let all = "report-status atomic push-options push-cert=nonce";

        assert!(error(all, &options(true, option, Signing::Always), true).is_some());
        assert_eq!(
            error(all, &options(true, option, Signing::Always), false),
            None
        );
        assert_eq!(
            error(all, &options(true, option, Signing::IfAsked), false),
            None
        );
        assert_eq!(error(all, &options(false, &[], Signing::Never), true), None);
        assert_eq!(
            error(
                "report-status",
                &options(true, option, Signing::Always),
                true
            ),
            missing("push-cert")
        );
        assert_eq!(
            error(
                "report-status",
                &options(true, option, Signing::IfAsked),
                true
            ),
            missing("atomic")
        );
        assert_eq!(
            error(
                "report-status push-cert=n",
                &options(false, option, Signing::Always),
                true
            ),
            missing("push-options")
        );
        assert_eq!(
            error(
                "report-status",
                &options(false, &[], Signing::IfAsked),
                true
            ),
            None
        );
    }

    #[test]
    fn reported_status_uses_the_last_status_and_finds_no_missing_ones() {
        let name = |n: &str| gix::refs::FullName::try_from(n).expect("valid ref name");
        let reported = vec![
            (BString::from("refs/heads/a"), Ok(())),
            (BString::from("refs/heads/a"), Err("dup".to_owned())),
            (BString::from("refs/heads/b"), Ok(())),
        ];
        assert_eq!(
            reported_status(&reported, &name("refs/heads/a")),
            Some(Status::Rejected(Rejection::Remote("dup".into())))
        );
        assert_eq!(
            reported_status(&reported, &name("refs/heads/b")),
            Some(Status::Ok)
        );
        assert_eq!(reported_status(&reported, &name("refs/heads/c")), None);
    }
}
