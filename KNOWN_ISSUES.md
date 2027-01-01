# Known issues

This register lists the known gix issues that affect gitperoxide.

- **Worked around**: gitperoxide takes a different path from gix. The entry is paired with a
  test-suite scenario that reproduces the issue; when a driver written against the gix API alone
  passes that scenario, the entry is considered resolved.
- **Accepted**: gitperoxide behaves as gix does. The result differs from git but is valid on disk.
- **Deferred**: gitperoxide is affected and does not work around the issue. Some of these entries
  make gitperoxide fail instead of giving a wrong result; each entry says how gitperoxide behaves.
  The entries are checked again with each gix upgrade.

## Configuration and hooks

### URL rewrites

gix 0.91 rewrites URLs with `url.<base>.insteadOf` and `pushInsteadOf` in another way than git:
between matches of the same length it does not take the one git takes (the first one, with the bases
in the order in which they first appear), a key without a value, on which git fails, is ignored, and
the result is normalized.

- **Affects:** Finding the URLs to push to, fetch from and clone, and the remote whose
  remote-tracking refs a push to a URL updates.
- **Handling:** gitperoxide reads the remotes and rewrites from the configuration itself, as git
  does, and fails with `Error::Unsupported` for settings on which git fails.
- **Category:** Worked around
- **Scenarios:** `url_pushes_update_the_tracking_refs_of_the_only_matching_remote`,
  `named_pushes_go_to_every_push_url`, `settings_that_git_fails_on_are_refused`

### URLs in included files

gix 0.91 uses a URL that a file included with `hasconfig:remote.*.url` has for a remote. git fails
if such a file has one.

- **Affects:** Clones where the configuration of the user has such a file: the included URL could
  come before the one the caller gave.
- **Handling:** A clone fails with `Error::Unsupported` before connecting if the remote has another
  URL.
- **Category:** Worked around
- **Scenarios:** `urls_of_included_files_are_refused`

### Several paths in one include section

gix 0.91 places each file of an `[include]` or `[includeIf]` section right after that section, so
where one section has several `path` values, the files are read in reverse order. git reads them in
the order they are written.

- **Affects:** Settings whose order counts and that come from several files included by one section:
  the order of `http.extraHeader` headers and of credential helpers, and which value of a setting
  read once applies.
- **Handling:** Not detected. Include each file from a section of its own to keep git's order.
- **Category:** Deferred
- **Scenarios:** `several_paths_of_one_include_section_are_read_in_reverse`

### `includeIf "worktree:"` and `includeIf "hostname:"`

gix-config 0.63 does not know the conditions `includeIf "worktree:<path>"` and
`includeIf "hostname:<pattern>"`, which git has since 2.56 and 2.98, and leaves such files out.

- **Affects:** Pushes, fetches, clones and checkouts with settings in such a file.
- **Handling:** Where hooks are looked for, gitperoxide fails with `Error::Unsupported` if the
  configuration has such a condition. Other settings of the file are not read.
- **Category:** Deferred
- **Scenarios:** `hooks_are_found_where_git_finds_them`

### `core.hooksPath`

gix 0.91 looks for a relative `core.hooksPath` with `:(optional)` in the current directory of the
process, and takes `%(prefix)/` for the directory of the running executable.

- **Affects:** Pushes, fetches, clones, pulls, checkouts and index updates, which are refused if
  git would run a hook.
- **Handling:** gitperoxide reads the setting itself, and fails with `Error::Unsupported` for
  `%(prefix)/`.
- **Category:** Worked around
- **Scenarios:** `hooks_are_found_where_git_finds_them`

## Credentials

### Errors from storing or erasing credentials

gix 0.91 fails the whole operation when the credentials callback returns an error for storing or
erasing credentials. git ignores credential helpers that fail there.

- **Affects:** Pushes to, and fetches and clones from, servers that require credentials, with a
  callback or helper that cannot store or erase.
- **Handling:** gitperoxide ignores errors from those two actions, so an accepted request succeeds
  and refused credentials remain an authentication failure.
- **Category:** Worked around
- **Scenarios:** `callback_errors`

### Credentials in the URL

reqwest sends a user name or password found in the URL as Basic credentials by itself, on some
requests only and also over plain http, regardless of the credentials callback. gix-transport only
takes credentials from a URL that has both.

- **Affects:** URLs like `https://user@host/repo.git`.
- **Handling:** gitperoxide refuses such URLs with `Error::Unsupported` before connecting. git uses
  them.
- **Category:** Worked around
- **Scenarios:** `credentials_in_the_url_are_not_supported`, `credentials_in_urls_are_refused`

### Credentials asked for by a POST

gix 0.91 asks for credentials only when the initial `info/refs` request is answered with 401. git
also asks when a POST is answered with 401 and sends it again.

- **Affects:** Servers that allow reading the refs anonymously and require credentials for the POST.
- **Handling:** The push, fetch or clone fails without asking for credentials: with
  `Error::Authentication` when the 401 answer is received, otherwise with the error from sending the
  request body. No ref is changed.
- **Category:** Deferred
- **Scenarios:** `a_401_on_the_post_only_fails`

### Credentials over plain http

gix-transport does not send credentials over plain http unless its
`http-client-insecure-credentials` feature is enabled, which gitperoxide does not enable. git sends
them.

- **Affects:** Servers on `http://` that require credentials, including when a redirect leads there.
- **Handling:** gitperoxide does not call the credentials callback or run helpers when the URL the
  credentials would be sent to is `http://`, and fails with `Error::Authentication`. This is a
  deliberate safety default, not a defect.
- **Category:** Accepted
- **Scenarios:** `credentials_are_not_sent_over_plain_http`, `callback_is_not_called_for_plain_http`

### Secrets in error messages

The errors of gix-transport 0.63 and reqwest show whole URLs, also those that a redirect led to.

- **Affects:** Errors of pushes and fetches whose URL has a token as its query, or that were
  redirected to such a URL.
- **Handling:** gitperoxide replaces such errors by ones with the same messages, without user names,
  passwords and queries.
- **Category:** Worked around
- **Scenarios:** `errors_do_not_show_secrets_in_urls`

## Redirects

### Credentials for the location of a redirect

After a redirect, when the new location answers 401, gix 0.91 asks for credentials for the new
location and sends them there, also on another host or port. git does the same.

- **Affects:** Remotes that redirect to another host or port that requires credentials. A callback
  that returns a token without checking the URL would send it to the other host.
- **Handling:** gitperoxide asks for credentials only when the URL they would be sent to has the
  host and port of the remote's URL (or is its https upgrade on the same port or from 80 to 443),
  and otherwise fails with `Error::Authentication`. To use the new location, change the remote's
  URL.
- **Category:** Worked around
- **Scenarios:** `credentials_are_not_asked_for_where_a_redirect_leads`,
  `credentials_are_not_requested_for_another_host_or_port`,
  `credentials_are_not_requested_after_an_upgrade_to_another_port`,
  `callbacks_are_asked_about_the_new_location`

### Credentials in the location of a redirect

gix 0.91 keeps a user name or password from a redirect's location in the URL it sends later requests
to, and reqwest sends them as Basic credentials on the POST. A helper or callback would also be
asked with them. git does not send them.

- **Affects:** Remotes whose redirect location contains credentials.
- **Handling:** gitperoxide fails with `Error::Unsupported` before the POST, without asking for
  credentials.
- **Category:** Worked around
- **Scenarios:** `credentials_in_a_redirect_location_are_not_supported`,
  `credentials_in_urls_are_refused`

### Redirects from https to http

gix 0.91 does not follow a redirect from https to plain http. git does.

- **Affects:** Remotes that redirect to `http://`.
- **Handling:** The push, fetch or clone fails with `Error::Handshake`. This is a deliberate safety
  default, not a defect.
- **Category:** Accepted
- **Scenarios:** `a_downgrade_to_plain_http_is_not_followed`

### Redirects with extra headers

gix 0.91 does not follow redirects when `http.extraHeader` is set, since the extra headers could
carry credentials to another host. git follows them.

- **Affects:** Remotes that redirect, with `http.extraHeader` configured in `[http]` or in an
  `[http "<url>"]` section that matches the remote's URL.
- **Handling:** The push, fetch or clone fails with `Error::Handshake`. This is a deliberate safety
  default, not a defect.
- **Category:** Accepted
- **Scenarios:** `extra_headers_stop_redirects`

### Redirects after authentication

With `http.followRedirects` at its default (`initial`), gix 0.91 follows redirects of the first
request only, so the request repeated with credentials after a 401 is not redirected. git follows
that redirect but then sends the POST to the old URL, so it fails too.

- **Affects:** Pushes to remotes that redirect only after authentication.
- **Handling:** The push fails with `Error::Handshake`. Setting `http.followRedirects=true` makes
  the push succeed, with git as well.
- **Category:** Deferred
- **Scenarios:** none

### Redirected POSTs of a push

With `http.followRedirects=true`, gix 0.91 cannot resend the body of a redirected receive-pack POST.
git resends it.

- **Affects:** Pushes to remotes that redirect the POST.
- **Handling:** The push fails; the remote ref is unchanged.
- **Category:** Deferred
- **Scenarios:** none

### Redirected POSTs of a fetch

With `http.followRedirects=true`, after one POST was redirected to another host, gix 0.91 sends the
next one there with the `Authorization` header. A fetch has several POSTs.

- **Affects:** Fetches from remotes that redirect POSTs, or that redirect only after authentication.
- **Handling:** gitperoxide takes `http.followRedirects=true` as `initial` for fetches, so that only
  the first request is redirected, and such a fetch fails. To fetch from the new location, change
  the remote's URL.
- **Category:** Worked around
- **Scenarios:** `redirected_posts_reach_no_other_host`,
  `redirects_after_authentication_are_not_followed`

### Number of redirects

gix 0.91 follows up to 49 redirects; git follows up to 20.

- **Affects:** Chains of 21 to 49 redirects.
- **Handling:** gitperoxide follows them, with the same rules for credentials.
- **Category:** Accepted
- **Scenarios:** none

## HTTP client

### TLS settings

The reqwest backend of gix 0.91 does not read git's `http.sslCAInfo`, `http.sslVerify`,
`http.sslCert` and related settings.

- **Affects:** Pushes, fetches and clones over https that rely on those settings.
- **Handling:** gitperoxide reads them, and the variables that take their place, and configures
  reqwest with them. What reqwest cannot do, such as `http.pinnedPubkey`, is refused with
  `Error::Unsupported`; the documentation of the `push` module has the list. These differences from
  git remain:
  - `http.sslCAInfo` without `http.sslCAPath` takes the place of the certificates of the system, as
    with git on macOS, Fedora and Arch. On Debian and Alpine, where curl has a default directory of
    certificates, git trusts those of the system too.
  - git built with GnuTLS trusts only the certificates of `http.sslCAPath`, and not those of the
    system. Here they add to each other, as with OpenSSL.
  - In the directory of `http.sslCAPath`, a file is used if its name has the form of a hash. OpenSSL
    also compares the hash with the certificate.
  - rustls refuses a remote whose certificate is that of a CA itself (self-signed with `CA:TRUE`),
    also if `http.sslCAInfo` names it. Use a certificate that is not one of a CA, or `native-tls`.
  - Where `http.sslCAInfo` names the certificate of the remote itself, and another CA signed it,
    rustls does not trust it. Name the certificate of that CA.
  - rustls does not accept a certificate that has the name of the remote in its common name only,
    without a subject alternative name.
  - A certificate in the form `BEGIN TRUSTED CERTIFICATE` of OpenSSL is not read.
  - Settings that are not followed and not refused, such as `http.sslCipherList` and
    `http.schannelCheckRevoke`, may make git stricter.
- **Category:** Worked around
- **Scenarios:** `tests/tls_settings.rs`

### Proxies

The reqwest backend of gix 0.91 ignores `http.proxy` (#3015).

- **Affects:** Pushes, fetches and clones that need a proxy configured in git.
- **Handling:** gitperoxide chooses the proxy as git does, from `remote.<name>.proxy`, `http.proxy`
  and the variables, and configures reqwest with it. The documentation of the `push` module has
  the rules and what is refused. These differences from git remain:
  - A user name and password are sent with the method basic from the first request on. git sends
    them once the proxy asks, with the strongest method it offers. So a proxy that does not ask, or
    that has a stronger method, gets a password that git would not send, unless
    `http.proxyAuthMethod` is `basic`.
  - A proxy that does not take the method basic, but only digest, NTLM or Negotiate, cannot be used
    with a user name.
  - Unless `http.proxyAuthMethod` is `basic`, a password from a credential helper that a proxy
    refuses is not erased, as the proxy may want another method.
  - After a redirect from http to another host over http, reqwest does not send the user name and
    password to the proxy again, which then refuses the request. Use the URL to which the remote
    redirects.
  - git has the credential helpers store or erase a password that is in the URL of a proxy, too.
    gitperoxide does so only with what they gave.
  - A SOCKS 5 proxy that takes only connections without a login refuses one with a user name. git
    connects. The user name, the password and the host of the remote can have about 230 bytes
    together.
  - A proxy must answer a CONNECT request with the status 200. git takes any from 200 to 299.
  - In `no_proxy`, IPv6 addresses in brackets or not in their short form and networks of them count
    too. Some versions of curl do not find these.
  - An empty host (`http://`) is an error. git connects without a proxy.
  - With `socks4`, a remote for which an IPv6 address is found first cannot be reached. Use
    `socks4a`.
- **Category:** Worked around
- **Scenarios:** `tests/proxy_settings.rs`

### Interrupts and servers that stop responding

The interrupt flag is only checked between reads, and the blocking reqwest client has no idle
timeout (#135, #2835).

- **Affects:** A push to a server that stops responding does not return. A fetch returns after
  reqwest's default timeout of 30 seconds, also if it is interrupted before.
- **Handling:** Set another timeout through `Prepare::with_http_client()`. gitperoxide does not
  watch for stalls, since gix's HTTP worker thread and connection cannot be stopped from outside.
- **Category:** Deferred
- **Scenarios:** none

## Refs and reflogs

### Directory conflicts with packed refs

A gix 0.91 ref transaction does not check a new ref name against packed refs for a directory
conflict (`a` and `a/b`). Conflicts with loose refs and reflogs are detected.

- **Affects:** Creating remote-tracking refs after a push. When the conflicting ref is packed
  without a reflog, as `git clone` leaves remote-tracking refs, both `a` and `a/b` would exist,
  which git never creates.
- **Handling:** Before creating a remote-tracking ref, gitperoxide checks loose and packed refs for
  a conflict in both directions and reports the failure on the ref's result instead of writing.
- **Category:** Worked around
- **Scenarios:** `tracking_ref_name_conflicts_do_not_fail_the_push`

### Refs that differ only in case

gix 0.91 locks every ref with a file of its own, also in a transaction that only writes packed refs.

- **Affects:** Clones of repositories with refs whose names differ only in case, where the file
  system ignores case: the files are the same, and the transaction fails. It also takes time for
  many refs.
- **Handling:** A clone writes the packed refs of the new repository itself, with both names, as git
  does.
- **Category:** Worked around
- **Scenarios:** `branches_may_differ_only_in_case`

### Reftables

gix 0.91 opens repositories whose refs are stored as reftables, but reads no refs from them and
writes loose files, which git does not read.

- **Affects:** Repositories made with `git init --ref-format=reftable`.
- **Handling:** Push, fetch and checkout fail with `Error::Unsupported` before anything is sent or
  changed.
- **Category:** Deferred
- **Scenarios:** `reftable_repositories_are_refused`

### Previous value of reflog-only edits

A gix 0.91 ref transaction offers no way to set the previous value of a reflog-only edit
(`RefLog::Only` without `deref`); it is recorded as zero. A `deref` edit records it correctly but
follows at most four symbolic refs.

- **Affects:** Reflog lines of symbolic remote-tracking refs (such as `origin/HEAD`) when the pushed
  ref is up to date, when the chain of symbolic refs is longer than four, or when the pushed ref is
  deleted.
- **Handling:** A push writes the reflog lines of remote-tracking refs itself, as fetch does, with
  the previous values git records.
- **Category:** Worked around
- **Scenarios:** `up_to_date_through_a_symbolic_tracking_ref_writes_reflog_lines`,
  `chains_of_symbolic_tracking_refs`, `deletions_through_symbolic_tracking_refs`

### Reflog of `HEAD` when switching to a branch

A gix 0.91 ref transaction that sets a ref with a symbolic value (`HEAD` to a branch) writes no
reflog line.

- **Affects:** The reflog of `HEAD` in `checkout::switch`.
- **Handling:** gitperoxide writes the reflog line itself, as git does, and updates `HEAD` with the
  transaction's reflog disabled.
- **Category:** Worked around
- **Scenarios:** `branch_to_another_branch`

### Reflog of `HEAD` when detaching

A gix 0.91 ref transaction without `deref` that sets a ref whose value is symbolic to an id (a
branch to a detached `HEAD`) records the old value of the reflog line as zero; git records the id it
led to.

- **Affects:** The reflog of `HEAD` in `checkout::detach`.
- **Handling:** gitperoxide writes the reflog line itself, as git does, and updates `HEAD` with the
  transaction's reflog disabled.
- **Category:** Worked around
- **Scenarios:** `branch_to_a_detached_head`

### Reflog lines without a change

A gix 0.91 ref transaction leaves out the reflog line where the old and the new value are the same;
git writes it for an update of a symbolic ref.

- **Affects:** A `checkout::switch` to the branch `HEAD` refers to, or to another branch at the same
  commit.
- **Handling:** gitperoxide writes the reflog line itself, as git does, and updates `HEAD` with the
  transaction's reflog disabled.
- **Category:** Worked around
- **Scenarios:** `branch_to_the_same_branch_keeps_or_discards_changes`

### Locks of refs that get reflog lines

A gix 0.91 ref transaction locks only the ref it changes, and releases the lock of a ref whose value
does not change before it returns. git also locks each symbolic ref and `HEAD` that gets a reflog
line for the update, and keeps the lock of an unchanged ref while it writes the lines.

- **Affects:** Remote-tracking refs written by `push`, where a symbolic ref or `HEAD` leads to
  them; and the refs `fetch` and `push` change, where a symbolic ref or `HEAD` leads to them.
- **Handling:** Where the value of a remote-tracking ref does not change, or it is deleted, `push`
  holds the locks itself, in git's order (the symbolic refs, the ref, `HEAD`), and reads the refs
  again under them. One lock stays out of that order: for a deletion, the gix transaction takes the
  lock of `packed-refs` with the ref's, before `HEAD`'s, where git takes it after all others. Only
  where both git and gitperoxide wait for locks without limit (a negative
  `core.filesRefLockTimeout`) can that make them wait for each other. Where a ref is changed, the symbolic refs and `HEAD` that get its line are not
  locked: a line can be appended while another program holds their lock, which git would wait for
  or fail on. Taking those locks before the transaction is not the answer for `fetch`: when the
  lock of `HEAD` is held, git's `fetch` still moves the ref, leaves out only that line, and exits
  with an error, whereas taking the lock first would fail before moving the ref.
- **Category:** Worked around (`push`, unchanged values and deletions), Deferred (changed values)
- **Scenarios:** `unchanged_tracking_refs_are_locked_for_their_reflog_lines`,
  `deleted_tracking_refs_are_locked_for_their_reflog_lines`,
  `locks_leave_the_directories_of_refs_in_place`

### Existing reflogs with `core.logAllRefUpdates=false`

A gix 0.91 ref transaction does not append to a reflog that exists when `core.logAllRefUpdates` is
false; git does.

- **Affects:** `checkout::switch` and `checkout::detach` in such repositories, and the reflogs of
  remote-tracking refs after a push.
- **Handling:** `checkout::switch`, `checkout::detach` and push write the reflog lines themselves,
  as git does.
- **Category:** Worked around
- **Scenarios:** `reflog_settings`,
  `existing_tracking_reflogs_are_appended_to_without_log_all_ref_updates`

### Merge bases in shallow repositories

gix 0.91 finds merge bases through the history past the shallow boundary of a shallow repository,
where git stops at the boundary. That history may be incomplete, and git does not count it.

- **Affects:** Whether an update is a fast-forward, in push, fetch and pull from a shallow
  repository whose commits past the boundary are present.
- **Handling:** In a shallow repository, gitperoxide tells whether a commit is an ancestor of
  another with a walk of its own, which stops at the boundary.
- **Category:** Worked around
- **Scenarios:** `shallow_repositories_send_their_boundary`

### Changes of the shallow boundary

A `gix::Repository` of gix 0.91 reads the boundary of a shallow repository again only if the time of
its file is later than before. A change is missed if the file system keeps times only coarsely, or
if the clock was set back.

- **Affects:** Fetch, pull and push with a repository that was opened before the boundary changed.
  What is missed can make an update look like one that is not a fast-forward, or the other way
  around.
- **Handling:** Fetch and pull read the file themselves. Push uses the boundary that gix knows, as
  what it sends goes by that too. Open the repository again before a push to be sure.
- **Category:** Worked around for fetch and pull, deferred for push
- **Scenarios:** `the_boundary_is_read_again_whatever_its_time`

### `core.logAllRefUpdates` in new repositories

When gix 0.91 creates a repository, it always writes `core.logAllRefUpdates=true` to its
configuration. git does so only if it is not set elsewhere.

- **Affects:** Clones where the user sets `core.logAllRefUpdates`.
- **Handling:** A clone removes the setting and writes it only where git does.
- **Category:** Worked around
- **Scenarios:** `settings_are_followed`

## Push

### Broken `.gitmodules`

gix 0.91 reads a configuration file whole or not at all, and does not tell where an error is. git
reads a `.gitmodules` up to the error, and for one of a commit, or from the index or `HEAD`, goes
on with what it read.

- **Affects:** The check of `push.recurseSubmodules`, which finds submodules by `.gitmodules`.
- **Handling:** gitperoxide reads `.gitmodules` with a reader of its own that follows git's.
- **Category:** Worked around
- **Scenarios:** `submodules_are_found_by_name_at_their_current_path`

### Grafts and promisor remotes

gix 0.91 does not apply grafts (`info/grafts`, `GIT_GRAFT_FILE`) to history, and does not fetch
objects that a partial clone lacks.

- **Affects:** The check of `push.recurseSubmodules`, which walks the history of the superproject
  and of submodules.
- **Handling:** Where the check reaches a graft, or an object that the superproject or a
  submodule with a promisor remote lacks, the push fails with `Error::SubmoduleCheck`.
- **Category:** Deferred
- **Scenarios:** `grafts_stop_the_check`, `objects_a_promisor_remote_would_bring_stop_the_check`,
  `gitmodules_a_promisor_remote_would_bring_stop_the_check`

## Fetch

### New tags on known commits

The fetch of gix 0.91 (`Prepare::receive()`) does not fetch new tags that point to commits that are
already there.

- **Affects:** Tags that are added to a commit after it was fetched, as for a release.
- **Handling:** gitperoxide decides itself which tags to fetch.
- **Category:** Worked around
- **Scenarios:** `tags_added_to_known_commits`

### Missing objects

The fetch of gix 0.91 only looks at whether the objects that refs point to exist, and fails if a
local ref points to a missing object.

- **Affects:** Repositories that lack objects, which a fetch could bring back, and packs that lack
  objects, after which refs would point to an incomplete history.
- **Handling:** gitperoxide checks that everything new is there before it changes refs, as git does,
  and asks for everything if something is missing.
- **Category:** Worked around
- **Scenarios:** `objects_that_are_there_without_what_they_lead_to_are_fetched`,
  `refs_without_their_objects`, `incomplete_packs_change_no_refs`

### Reflogs of fetched refs

The fetch of gix 0.91 writes its reflog messages by the name of the local ref (`storing ref`), and
needs a committer, without which it fails after the pack was written.

- **Affects:** The reflogs of fetched refs.
- **Handling:** gitperoxide updates the refs and their reflogs itself.
- **Category:** Worked around
- **Scenarios:** `first_fetch`, `committers_are_needed_only_for_reflogs`

### Remotes without `include-tag`

gix-protocol 0.69 fails if it is to ask for annotated tags along with commits and the remote does
not offer `include-tag`.

- **Affects:** Fetching tags from such remotes.
- **Handling:** gitperoxide asks for them only if the remote offers it, and fetches them afterwards
  otherwise.
- **Category:** Worked around
- **Scenarios:** `tags_follow_if_the_remote_cannot_include_them`

### Commits past the shallow boundary

When gix 0.91 tells the remote which commits are there, it goes on past the boundary of a shallow
repository. The remote then leaves out what these commits lead to, which may be missing.

- **Affects:** Fetches into shallow repositories that have commits past the boundary, such as after
  their history was shortened.
- **Handling:** gitperoxide gives gix the commits at the boundary without their parents, and does
  not use the commit-graph there.
- **Category:** Worked around
- **Scenarios:** `commits_past_the_boundary_are_not_taken_as_there`

### Shallow remotes before protocol v2

Over protocol v0 and v1, gix-protocol 0.69 can refuse a fetch from a shallow remote, but not only
where the fetch would change the local boundary.

- **Affects:** Shallow repositories that were fetched from a shallow remote: no later fetch works.
- **Handling:** In a shallow repository, gitperoxide leaves out the boundary that the remote tells,
  and checks afterwards that the received history is complete down to the local one.
- **Category:** Worked around
- **Scenarios:** `shallow_repositories_can_fetch_from_shallow_remotes`,
  `a_shallow_remote_does_not_make_the_repository_shallow`

### Depth before protocol v2

Over protocol v0 and v1, gix-protocol 0.69 always asks for `deepen-relative` if the remote offers
it. The remote then counts a depth from the present boundary instead of from the tips. To extend the
history, gix sends a line of protocol v2, on which the remote fails.

- **Affects:** Limiting and extending the history over these protocols.
- **Handling:** gitperoxide hides the capability from gix unless the history is to be extended, and
  then asks for that by the capability alone.
- **Category:** Worked around
- **Scenarios:** `history_is_limited_and_extended`

### Shallow boundary of incomplete packs

gix-protocol 0.69 writes the new boundary of a shallow repository before it is known whether the
pack has all objects that are needed for it.

- **Affects:** Fetches with a depth: with an incomplete pack, the history of refs would be broken.
- **Handling:** gitperoxide lets gix change a copy of the file, and writes the boundary itself, as
  git does, after it checked that everything is there.
- **Category:** Worked around
- **Scenarios:** `incomplete_packs_do_not_change_the_boundary`,
  `histories_of_other_refs_stay_complete`

### Remotes that do not send a pack

gix-protocol 0.69 asks a remote of protocol v0 or v1 again without end if it does not send a pack
after it was told that nothing more comes.

- **Affects:** Fetches and clones from such remotes, which never end, or panic in debug builds.
- **Handling:** gitperoxide fails with `Error::Protocol`.
- **Category:** Worked around
- **Scenarios:** `a_remote_that_never_sends_a_pack_is_an_error`

## Checkout: worktree and index

### Checkout into an existing worktree

`gix_worktree_state::checkout()` overwrites tracked files that were modified in the worktree, and
does not remove files that the new tree no longer has. It is written for checking out into a new
worktree.

- **Affects:** Checkout into an existing worktree.
- **Handling:** gitperoxide does not use it: it removes and writes files itself, after checking each
  path for local changes.
- **Category:** Worked around
- **Scenarios:** `files_are_added_modified_and_removed`

### Writing over existing files

`gix_worktree_state` 0.38 writes an existing file by opening it again, which also changes other hard
links to it, and does not set the executable bit with `core.fileMode=false`; git creates a new file
with the mode of the index entry. Its earlier versions kept the executable bit of a file that became
`100644` (#1784), lost it behind a delayed process filter (#1783), both fixed by #2730, and followed
a symbolic link at the path being written (#2811).

- **Affects:** Checkout of executable files and symbolic links into an existing worktree.
- **Handling:** gitperoxide does not use it: it removes what is at the path, without following
  symbolic links, and creates the file with `0777` or `0666` reduced by the umask, or the symbolic
  link. Where the caller allows filter drivers, their output is copied into the new file.
- **Category:** Worked around
- **Scenarios:** `executable_bit_removed`, `executable_bit_added_hard_link`,
  `filemode_off_new_executable`, `untracked_link_at_new_file`,
  `executable_files_with_a_filter_are_not_supported`

### Symbolic links named `.gitmodules`

gix-index 0.59 validates the names of a tree without their mode when it makes an index from it
(`State::from_tree`), so a symbolic link named `.gitmodules`, or a name a filesystem treats as such,
passes. git refuses it as an invalid path.

- **Affects:** Checkout of a tree with such a symbolic link.
- **Handling:** gitperoxide checks the target tree's symbolic links with gix-validate and refuses
  them with `Error::InvalidPath` before anything is changed.
- **Category:** Worked around
- **Scenarios:** `symbolic_links_named_gitmodules_are_refused`

### Entries marked assume-unchanged

gix-status 0.38 skips index entries marked assume-unchanged (`ASSUME_VALID`) without examining their
files. git examines them before a checkout overwrites or removes them.

- **Affects:** Checkout into a worktree with assume-unchanged entries, whose local changes would go
  unnoticed.
- **Handling:** gitperoxide compares a copy of the index without the mark with the worktree, and
  keeps the mark in the index it writes.
- **Category:** Worked around
- **Scenarios:** `row_9b`, `row_9c`

### Index versions and extensions

gix-index 0.59 writes index versions 2 and 3 only, and cannot create the cache-tree (`TREE`)
extension for a new index.

- **Affects:** Checkouts and index updates in a repository whose index is in version 4, or has
  extensions such as the cache-tree, the untracked cache or a split index.
- **Handling:** gitperoxide writes the index in version 2 (or 3) without extensions. git reads it
  and recreates the extensions when it needs them, except for the one that records resolved
  conflicts: after an index update resolved one, `git checkout -m` cannot bring it back.
- **Category:** Accepted
- **Scenarios:** none

### Emptied files with a recorded size of zero

git records a size of zero for a file whose content has to be compared, and takes an empty file
with that size as changed unless its blob is empty, too. gix-status 0.38 reports such a file as
unchanged if its modification time is the recorded one.

- **Affects:** Finding local changes, where a file was emptied and has the recorded time.
- **Handling:** `checkout::restore()` writes a file with a recorded size of zero whose blob is not
  empty. A checkout of a whole tree takes the emptied file as unchanged.
- **Category:** Deferred
- **Scenarios:** `a_file_that_was_emptied_is_found`

### Index files with the time of their lock

gix 0.91 keeps the index that `Repository::index()` read until the index file has a newer
modification time. An index update gives the file the time at which it was locked, so that a file
changed during the update is compared by content.

- **Affects:** Reading the index through gix after an index update, on a filesystem with coarse
  timestamps or after an index with a time in the future.
- **Handling:** Where the time of the lock is not newer than that of the previous index, the file
  gets a time just after it, if that is within the same second. `index::read()` always reads the
  file.
- **Category:** Accepted
- **Scenarios:** `an_index_from_the_future_does_not_hide_changes`

### Patterns

gix-pathspec 0.23 reads some patterns in another way than git: `/` selects everything, and the
`(top)` of `:!(top)x` is magic, not a part of the path. Of several patterns that match a path, only
one is reported, so that it cannot be told which matched nothing.

- **Affects:** Index updates by pattern.
- **Handling:** gitperoxide reads and matches the patterns itself, and uses gix for the part that
  starts with a wildcard.
- **Category:** Worked around
- **Scenarios:** `patterns_have_to_match_something`

### Case in bracket expressions

gix-glob 0.30 ignores case in bracket expressions where a pattern ignores case. git does not:
`:(icase)[M]x` does not match `mx`.

- **Affects:** Index updates with `icase` patterns, and with `core.ignoreCase`, patterns that
  exclude paths and rules in `.gitignore` files.
- **Handling:** None; gitperoxide does as gix does.
- **Category:** Accepted
- **Scenarios:** none

### Ignore files that cannot be opened

On Windows, gix-glob 0.30 takes a `.gitignore`, `info/exclude` or `core.excludesFile` that it may
not open for one that does not exist, so that the files it ignores would be added.

- **Affects:** `index::Prepare::add_all()`.
- **Handling:** gitperoxide opens the files first, and fails if it cannot.
- **Category:** Worked around
- **Scenarios:** none; `what_cannot_be_read_is_not_taken_for_deleted` and
  `rules_that_cannot_be_read_are_an_error` check this on Unix

### Relative paths of ignore files

gix 0.91 looks for a relative `core.excludesFile` from the current directory of the process. git,
which works from the root of the worktree, finds it there.

- **Affects:** `index::Prepare::add_all()`.
- **Handling:** gitperoxide fails with `Error::Unsupported`.
- **Category:** Deferred
- **Scenarios:** `rules_that_cannot_be_read_are_an_error`

## Checkout: attributes and conversion

### Precedence of `info/attributes`

gix 0.91 gives `$GIT_COMMON_DIR/info/attributes` lower precedence than `.gitattributes` files in
subdirectories; git gives it the highest (#3262).

- **Affects:** Deciding whether a file is converted when checked out, which gix can get wrong where
  git converts.
- **Handling:** Checkout fails with `Error::Unsupported` if `info/attributes` exists, also when
  checking out in a linked worktree of the repository.
- **Category:** Deferred
- **Scenarios:** none

### Expanded `$Id$`

gix-filter 0.37 replaces only `$Id$` with the `ident` attribute when writing files. git also
replaces an expanded `$Id: <id> $` with the current id, and leaves `$Id: ` forms with a space
inside. Both collapse the same forms when storing files (`ids_are_collapsed`).

- **Affects:** Checkout of files with the `ident` attribute whose blob has `$Id:` in it.
- **Handling:** Checkout fails with `Error::Unsupported` before anything is changed.
- **Category:** Deferred
- **Scenarios:** `co6_ident_expanded`, `co6_ident_expanded_space`

### `ident` with a value

gix-filter 0.37 applies `ident` with a value (`ident=x`); git applies it only when set.

- **Affects:** Checkout of files with such an attribute.
- **Handling:** Checkout fails with `Error::Unsupported` before anything is changed.
- **Category:** Deferred
- **Scenarios:** `conversions_are_not_supported`

### `core.safecrlf` when comparing files

gix-status 0.38 fails on a file that does not convert back to its blob when `core.safecrlf=true`,
which it reads into its filter pipeline. git checks `core.safecrlf` only when it writes objects.

- **Affects:** Checkout with `core.safecrlf=true` and such a file in the worktree.
- **Handling:** gitperoxide runs gix-status on a copy of the repository whose configuration sets
  `core.safecrlf=false` in memory.
- **Category:** Worked around
- **Scenarios:** `co6_safecrlf_not_round_trip`

### Values of `core.autocrlf`

gix 0.91 reads `core.autocrlf` leniently: a key without a value as false (git: true), `INPUT` as
false (git: input), and values git fails on, such as `bogus`, as false.

- **Affects:** Checkout with such settings, where gix would write other line endings than git.
- **Handling:** Checkout fails with `Error::Unsupported` for `core.autocrlf`, `core.safecrlf` and
  `core.eol` without a value or with a value that gix does not read strictly, in any file of the
  configuration.
- **Category:** Worked around
- **Scenarios:** `co6_autocrlf_without_value`, `co6_autocrlf_upper_input`,
  `conversion_settings_that_git_fails_on_are_not_supported`

### Unusual `.gitattributes` files

gix-attributes 0.38 applies lines of 2048 bytes or more, files of 100 MiB or more, lines after a NUL
in a blob, and a line starting with a byte order mark in a blob; git ignores them or reads them
otherwise. It also removes byte order marks other than that of UTF-8, and ignores a macro definition
in quotes (`"[attr]name" text`), which git accepts, also where octal escapes stand for its
characters. A pattern in quotes with an escaped NUL (`"a\000z"`) ends there for git only.

- **Affects:** Checkout where such a `.gitattributes` decides how a file is converted or compared.
- **Handling:** Checkout fails with `Error::Unsupported` for such `.gitattributes` blobs of the
  index and the target tree, `.gitattributes` files in the worktree, and system and global attribute
  files. The byte order mark of UTF-8 is accepted in the latter, where git removes it too. Any
  octal escape of an ASCII character in a pattern in quotes is refused.
- **Category:** Worked around
- **Scenarios:** `co6_long_line_2048`, `co6_attributes_nul`, `co6_attributes_bom`,
  `co6_worktree_attributes_long_line`, `co6_attributes_file_quoted_macro`

### Macros that are defined again

gix-attributes 0.38 takes over macro definitions into an `Outcome` only when the number of known
attribute names changed. A macro that the root `.gitattributes` defines again, with names that are
known already, keeps the definition of the global attribute file, where the `Outcome` was made
before the root was read.

- **Affects:** Finding the filter driver and other attributes of a path.
- **Handling:** gitperoxide makes the `Outcome` from an empty collection of names, as gix-filter
  does, so that all definitions are taken over at the first path.
- **Category:** Worked around
- **Scenarios:** `co6_attributes_file_macro_again`

### Which file is the global attribute file

gix 0.91 resolves a relative `core.attributesFile` from the current directory of the process, where
git takes the root of the worktree. It uses the default file for an empty value, where git uses
none, and takes an empty `XDG_CONFIG_HOME` as a relative path, where git ignores it. Without `HOME`,
it looks the home directory up, which git does not.

- **Affects:** `checkout`, `clone`, `pull` and `index`, wherever they convert files.
- **Handling:** gitperoxide finds the file by git's rules, and hands it to gix as an absolute
  `core.attributesFile` in a copy of the repository in memory. One that cannot be read is an
  error, where git warns and goes on without it.
- **Category:** Worked around
- **Scenarios:** `co6_attributes_file_relative`, `the_global_attribute_file_applies`,
  `the_default_global_attribute_file_applies`

### A global attribute file in the worktree under another path

A checkout that changes the global attribute file is refused where it writes files, as what git does
then depends on the order of the paths. gitperoxide compares paths to find out, following symbolic
links and ignoring case. Another path of the same directory that is no symbolic link, such as one
through `/System/Volumes/Data` on macOS, a mount, or a short name (`RUNNER~1`) on Windows, is not
recognized.

- **Affects:** Checkout, where `core.attributesFile` names a tracked file by such a path and the
  checkout changes that file. The files written may be converted differently than with git.
- **Handling:** None. Such a path has to be configured on purpose.
- **Category:** Deferred
- **Scenarios:** none

### Attribute and ignore files of the index

gix-worktree 0.60 reads attribute and ignore files from an index only if their entries have the mode
of a regular file that is not executable. git reads them whatever their mode is. Where a directory is
at the path in the worktree, gix reads the file of the index, and git takes the directory for an
empty file.

- **Affects:** Checkout, clone and index updates where the index or the target tree has an executable
  `.gitattributes`; index updates where the index has a symbolic link of that name, or a
  `.gitignore` with another mode that is marked skip-worktree; and those with such a directory.
- **Handling:** gitperoxide gives gix a copy of those entries with a mode that it reads, or with one
  that it leaves out. The modes in the index and in the worktree stay as they are.
- **Category:** Worked around

### The system attribute file

gix-path 0.14 takes `/etc/gitattributes` as the system attribute file off Windows. git reads
`$(prefix)/etc/gitattributes`, which may be elsewhere, such as `/opt/homebrew/etc/gitattributes`.
gix takes any value of `GIT_ATTR_NOSYSTEM` as true, git reads it as a boolean.

- **Affects:** Checkout where the system attribute file of git assigns conversions.
- **Handling:** On Windows, the file of Git for Windows applies where gix reads it. Elsewhere,
  gitperoxide checks `/etc/gitattributes`, `/usr/local/etc/gitattributes` and
  `/opt/homebrew/etc/gitattributes`, unless the options leave system attributes out or
  `GIT_ATTR_NOSYSTEM` is true, and fails with `Error::Unsupported` if one assigns attributes that
  may change what is written. A git installed with another prefix is not found, as gitperoxide does
  not run git.
- **Category:** Deferred
- **Scenarios:** none

### Clean filters when comparing files

gix-status 0.38 runs the clean filter driver of a file whose metadata changed, to compare it with
its blob. git compares the content only of racily clean files before a checkout.

- **Affects:** Checkout into a worktree with such files, which would run an external program.
- **Handling:** gitperoxide runs gix-status on a copy of the repository without `filter` sections.
  Without `run_filters(true)`, it refuses files to which a filter driver applies where it would
  have to compare or write them. With it, gitperoxide runs `clean` itself, only for files whose
  result changes what the checkout does.
- **Category:** Worked around
- **Scenarios:** `filter_drivers_are_never_run`, `converted_files_are_unchanged_once_cleaned`

### Filter drivers that do not answer

gix-filter 0.37 starts a driver and waits for it in blocking reads and writes, with no way to stop
it from outside: a Git LFS server that does not answer keeps the checkout waiting until `git-lfs`
gives up, which takes minutes, and an interrupt is not seen meanwhile.

- **Affects:** Checkout with filter drivers.
- **Handling:** gitperoxide starts and speaks to the drivers itself. The reads and writes run in
  threads of their own, every wait checks `should_interrupt`, and an interrupted checkout kills the
  drivers it started and changes nothing. A driver configured as a program with arguments, such as
  `git-lfs filter-process`, is started without a shell, as git for Windows starts it, so it is the
  process killed; git starts it with `sh -c`, which on Debian stays its parent. A command that
  needs a shell runs in `sh`: the programs it starts keep running until they next use their input
  or output, which are closed.
- **Category:** Worked around
- **Scenarios:** `interrupting_stops_drivers_that_do_not_answer`

### Attributes from a tree

gix 0.91 does not read `attr.tree` or `GIT_ATTR_SOURCE`, with which git reads the attributes from a
tree instead of the index and the worktree.

- **Affects:** Checkout with either set, where gix would convert and compare files with other
  attributes than git.
- **Handling:** Checkout fails with `Error::Unsupported` if `attr.tree` is in the configuration,
  whatever its trust, or `GIT_ATTR_SOURCE` is in the environment.
- **Category:** Worked around
- **Scenarios:** `co6_attr_tree`, `an_attribute_source_in_the_environment_is_not_supported`
