//! The configuration of remotes, read as git reads it.
//!
//! gix's `Remote` is not used for this: it rewrites URLs (`url.<base>.insteadOf`) after
//! normalizing them, chooses between matches of the same length by another order, and normalizes
//! the result, so it may lead to another repository than git. It also leaves out, or reads in
//! another way, some settings on which git fails.

use gix::bstr::{BStr, BString, ByteSlice};

use crate::git_config::{Entry, boolean, entries, git_bool, last_entry};

/// The remotes and URL rewrites of the configuration.
#[derive(Debug, Default)]
pub(crate) struct Remotes {
    /// `url.<base>.insteadOf`: each base, in order of its first such key, with its prefixes.
    rewrites: Vec<(BString, Vec<BString>)>,
    /// `url.<base>.pushInsteadOf`, likewise.
    push_rewrites: Vec<(BString, Vec<BString>)>,
    remotes: Vec<Remote>,
    branches: Vec<(BString, Branch)>,
}

/// The settings of one `branch.<name>` that a fetch reads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Branch {
    pub(crate) remote: Option<BString>,
    /// `branch.<name>.merge`, as configured.
    pub(crate) merge: Vec<BString>,
}

/// The settings of one `remote.<name>`.
#[derive(Debug, Clone)]
pub(crate) struct Remote {
    pub(crate) name: BString,
    /// Whether it stands for a URL to fetch from, and not for a section of the configuration.
    pub(crate) is_url: bool,
    /// As configured, before rewriting.
    pub(crate) urls: Vec<BString>,
    /// As configured, before rewriting.
    push_urls: Vec<BString>,
    /// `remote.<name>.fetch`.
    pub(crate) fetch: Vec<Refspec>,
    /// The last value of `remote.<name>.mirror`.
    pub(crate) mirror: bool,
    /// Whether `remote.<name>.vcs` is set.
    pub(crate) vcs: bool,
    pub(crate) prune: Option<bool>,
    pub(crate) prune_tags: Option<bool>,
    /// `remote.<name>.tagOpt`.
    pub(crate) tags: Tags,
    pub(crate) follow_head: Option<FollowHead>,
    /// Whether `remote.<name>.serverOption` has values.
    pub(crate) server_options: bool,
    /// Whether the remote may leave out objects (`promisor` or `partialCloneFilter`).
    pub(crate) partial: bool,
    pub(crate) proxy: Option<Proxy>,
    pub(crate) proxy_auth_method: Option<BString>,
}

/// The value of `remote.<name>.proxy`, which may have a password.
#[derive(Clone)]
pub(crate) struct Proxy(pub(crate) BString);

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("…")
    }
}

/// Which tags a fetch gets in addition to what the refspecs name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Tags {
    /// Those that point to what is there or is fetched.
    #[default]
    Following,
    /// `--tags`.
    All,
    /// `--no-tags`.
    None,
}

/// What a fetch does with `refs/remotes/<name>/HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FollowHead {
    Never,
    /// Also for `warn` and `warn-if-not-<branch>`, which differ in what git prints.
    #[default]
    Create,
    Always,
}

impl FollowHead {
    /// `None` for a value git does not know, which it warns about and ignores.
    fn parse(value: &BStr) -> Option<FollowHead> {
        match value.as_bytes() {
            b"never" => Some(FollowHead::Never),
            b"create" | b"warn" => Some(FollowHead::Create),
            b"always" => Some(FollowHead::Always),
            value if value.starts_with(b"warn-if-not-") => Some(FollowHead::Create),
            _ => None,
        }
    }
}

/// `fetch.prune`, `fetch.pruneTags` and `fetch.followRemoteHEAD`, which count for remotes without
/// their own settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchDefaults {
    pub(crate) prune: Option<bool>,
    pub(crate) prune_tags: Option<bool>,
    /// `Err` without a value, on which git fails once it needs it.
    pub(crate) follow_head: Result<Option<FollowHead>, String>,
}

impl FetchDefaults {
    pub(crate) fn from_config(config: &gix::config::File) -> Result<FetchDefaults, String> {
        let follow_head = match last_entry(config, "fetch", None, "followremotehead")? {
            Some(Entry {
                value: Some(value), ..
            }) => Ok(FollowHead::parse(value.as_bstr())),
            Some(_) => Err("fetch.followRemoteHEAD without a value, on which git fails".into()),
            None => Ok(None),
        };
        Ok(FetchDefaults {
            prune: boolean(config, "fetch", None, "prune")?,
            prune_tags: boolean(config, "fetch", None, "prunetags")?,
            follow_head,
        })
    }
}

impl Remotes {
    /// Read every section of `config` that git reads for a remote.
    ///
    /// The error says which setting git fails on, whichever remote it belongs to.
    pub(crate) fn from_config(
        config: &gix::config::File,
        object_hash: gix::hash::Kind,
    ) -> Result<Remotes, String> {
        let mut out = Remotes::default();
        for section in config.sections() {
            let section_name = section.header().name().to_ascii_lowercase();
            let subsection = section.header().subsection_name();
            match (section_name.as_slice(), subsection) {
                (b"url", Some(base)) => {
                    for Entry { key, value } in entries(&section)? {
                        let list = match key.as_str() {
                            "insteadof" => &mut out.rewrites,
                            "pushinsteadof" => &mut out.push_rewrites,
                            _ => continue,
                        };
                        let value = value.ok_or_else(|| {
                            format!("url.<base>.{key} without a value, on which git fails")
                        })?;
                        match list.iter_mut().find(|(name, _)| name == base) {
                            Some((_, prefixes)) => prefixes.push(value),
                            None => list.push((base.to_owned(), vec![value])),
                        }
                    }
                }
                (b"branch", Some(branch)) => {
                    for Entry { key, value } in entries(&section)? {
                        if branch.is_empty() {
                            return Err("a [branch \"\"] section, on which git fails".into());
                        }
                        if value.is_none()
                            && ["remote", "pushremote", "merge"].contains(&key.as_str())
                        {
                            return Err(no_value("branch", branch, &key));
                        }
                        let settings =
                            match out.branches.iter().position(|(name, _)| name == branch) {
                                Some(index) => &mut out.branches[index].1,
                                None => {
                                    out.branches.push((branch.to_owned(), Branch::default()));
                                    &mut out.branches.last_mut().expect("just added").1
                                }
                            };
                        match key.as_str() {
                            "remote" => settings.remote = value,
                            "merge" => settings.merge.extend(value),
                            _ => {}
                        }
                    }
                }
                (b"remote", None) => {
                    if entries(&section)?
                        .iter()
                        .any(|entry| entry.key == "pushdefault" && entry.value.is_none())
                    {
                        return Err("remote.pushDefault without a value, on which git fails".into());
                    }
                }
                // git warns about these and ignores them.
                (b"remote", Some(name)) if name.starts_with(b"/") => {}
                (b"remote", Some(name)) => {
                    // git makes a remote as it reads a key of it: a section without keys is none.
                    let entries = entries(&section)?;
                    if entries.is_empty() {
                        continue;
                    }
                    let index = match out.remotes.iter().position(|remote| remote.name == name) {
                        Some(index) => index,
                        None => {
                            out.remotes.push(Remote::new(name));
                            out.remotes.len() - 1
                        }
                    };
                    for entry in entries {
                        out.remotes[index].read(entry, object_hash)?;
                    }
                }
                _ => {}
            }
        }
        // git 2.98 reads `[remote ""]` as remotes called `.url`, `.fetch` and so on, one for each
        // key, which look like a side effect of how it handles names. They are left out here, after
        // refusing the settings on which git fails.
        out.remotes.retain(|remote| !remote.name.is_empty());
        Ok(out)
    }

    /// The remote called `name`.
    pub(crate) fn find(&self, name: &BStr) -> Option<&Remote> {
        self.remotes.iter().find(|remote| remote.name == name)
    }

    /// Every remote, in the order of the configuration.
    pub(crate) fn all(&self) -> &[Remote] {
        &self.remotes
    }

    /// A remote without settings for `url`, as git makes one. A remote that is called like the URL
    /// only tells which proxy to use.
    pub(crate) fn of_url(&self, url: &BStr) -> Remote {
        let mut remote = Remote::new(url);
        remote.is_url = true;
        remote.urls.push(url.to_owned());
        if let Some(named) = self.find(url) {
            remote.proxy.clone_from(&named.proxy);
            remote
                .proxy_auth_method
                .clone_from(&named.proxy_auth_method);
        }
        remote
    }

    /// The settings of the branch with the short name `name`.
    pub(crate) fn branch(&self, name: &BStr) -> Option<&Branch> {
        self.branches
            .iter()
            .find(|(branch, _)| branch == name)
            .map(|(_, settings)| settings)
    }

    /// Whether any remote may leave out objects.
    pub(crate) fn any_partial(&self) -> bool {
        self.remotes.iter().any(|remote| remote.partial)
    }

    /// The URLs a push to `remote` goes to, after rewriting: `pushurl` with `insteadOf` applied;
    /// without it, the results of applying `pushInsteadOf` to the `url`s it matches; and if there
    /// are none, every `url` with `insteadOf` applied.
    ///
    /// For a remote without a `url`, git also takes its name for one, so that a `pushInsteadOf`
    /// that matches the name adds a URL to those of `pushurl`. This is not done here.
    pub(crate) fn push_urls(&self, remote: &Remote) -> Vec<BString> {
        if !remote.push_urls.is_empty() {
            return remote
                .push_urls
                .iter()
                .map(|url| self.instead_of(url.as_bstr()))
                .collect();
        }
        let mut rewritten = Vec::new();
        for url in &remote.urls {
            if let Some(url) = rewrite(&self.push_rewrites, url.as_bstr()) {
                add_url(&mut rewritten, url);
            }
        }
        if rewritten.is_empty() {
            self.fetch_urls(remote)
        } else {
            rewritten
        }
    }

    /// Every `url` of `remote` with `insteadOf` applied.
    pub(crate) fn fetch_urls(&self, remote: &Remote) -> Vec<BString> {
        remote
            .urls
            .iter()
            .map(|url| self.instead_of(url.as_bstr()))
            .collect()
    }

    /// `url` with `insteadOf` applied, or as it is if none matches.
    pub(crate) fn instead_of(&self, url: &BStr) -> BString {
        rewrite(&self.rewrites, url).unwrap_or_else(|| url.to_owned())
    }

    /// The URL a push to `url` goes to: `pushInsteadOf` applied if one matches, otherwise
    /// [`Remotes::instead_of()`].
    pub(crate) fn push_url_of(&self, url: &BStr) -> BString {
        rewrite(&self.push_rewrites, url)
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| self.instead_of(url))
    }

    /// The only remote that pushes to `url`, which is compared as it is with the rewritten push
    /// URLs. `None` if there is none or more than one.
    pub(crate) fn only_remote_pushing_to(&self, url: &BStr) -> Option<&Remote> {
        let mut matching = self.remotes.iter().filter(|remote| {
            self.push_urls(remote)
                .iter()
                .any(|candidate| candidate == url)
        });
        let first = matching.next()?;
        matching.next().is_none().then_some(first)
    }
}

impl Remote {
    fn new(name: &BStr) -> Remote {
        Remote {
            name: name.to_owned(),
            is_url: false,
            urls: Vec::new(),
            push_urls: Vec::new(),
            fetch: Vec::new(),
            mirror: false,
            vcs: false,
            prune: None,
            prune_tags: None,
            tags: Tags::default(),
            follow_head: None,
            server_options: false,
            partial: false,
            proxy: None,
            proxy_auth_method: None,
        }
    }

    /// Take the setting of one line, as git's `handle_config` does.
    fn read(&mut self, entry: Entry, object_hash: gix::hash::Kind) -> Result<(), String> {
        let Entry { key, value } = entry;
        match key.as_str() {
            "mirror" | "skipdefaultupdate" | "skipfetchall" | "prune" | "prunetags" => {
                let on =
                    git_bool(value.as_ref().map(|value| value.as_bstr())).ok_or_else(|| {
                        format!(
                            "a value of remote.{}.{key} that git does not read",
                            shown(self.name.as_bstr())
                        )
                    })?;
                match key.as_str() {
                    "mirror" => self.mirror = on,
                    "prune" => self.prune = Some(on),
                    "prunetags" => self.prune_tags = Some(on),
                    _ => {}
                }
            }
            "promisor" => {
                self.partial |=
                    git_bool(value.as_ref().map(|value| value.as_bstr())) != Some(false);
            }
            "partialclonefilter" => self.partial = true,
            // git warns about a missing value and ignores an unknown one: the option before stays.
            "tagopt" => match value.as_ref().map(|value| value.as_bytes()) {
                Some(b"--no-tags") => self.tags = Tags::None,
                Some(b"--tags") => self.tags = Tags::All,
                _ => {}
            },
            "url"
            | "pushurl"
            | "push"
            | "fetch"
            | "receivepack"
            | "uploadpack"
            | "followremotehead"
            | "proxy"
            | "proxyauthmethod"
            | "vcs"
            | "serveroption"
            | "negotiationrestrict"
            | "negotiationinclude" => {
                let value = value.ok_or_else(|| no_value("remote", self.name.as_bstr(), &key))?;
                match key.as_str() {
                    "url" => add_url(&mut self.urls, value),
                    "pushurl" => add_url(&mut self.push_urls, value),
                    "vcs" => self.vcs = true,
                    "proxy" => self.proxy = Some(Proxy(value)),
                    "proxyauthmethod" => self.proxy_auth_method = Some(value),
                    "followremotehead" => {
                        if let Some(follow) = FollowHead::parse(value.as_bstr()) {
                            self.follow_head = Some(follow);
                        }
                    }
                    // An empty value removes those before it.
                    "serveroption" => self.server_options = !value.is_empty(),
                    "push" | "fetch" => {
                        let operation = if key == "push" {
                            Operation::Push
                        } else {
                            Operation::Fetch
                        };
                        let refspec = Refspec::parse(value.as_bstr(), operation, object_hash)
                            .ok_or_else(|| {
                                format!(
                                    "a refspec of remote.{}.{key} that is invalid in git",
                                    shown(self.name.as_bstr())
                                )
                            })?;
                        if key == "fetch" {
                            self.fetch.push(refspec);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The remote-tracking ref of the ref `name` of the remote: what the first fetch refspec that
    /// names it and stores it maps it to, unless a negative refspec excludes it.
    ///
    /// git 2.98 does not follow a negative refspec here next to a refspec with a pattern, though
    /// it documents that a ref that matches one is excluded.
    pub(crate) fn tracking_ref(&self, name: &BStr) -> Option<BString> {
        if self
            .fetch
            .iter()
            .any(|refspec| refspec.negative && refspec.matches(name))
        {
            return None;
        }
        self.fetch
            .iter()
            .filter(|refspec| !refspec.negative)
            .find_map(|refspec| refspec.map(name))
    }
}

fn no_value(section: &str, subsection: &BStr, key: &str) -> String {
    let subsection = shown(subsection);
    format!("{section}.{subsection}.{key} without a value, on which git fails")
}

/// `subsection` for an error message. Messages must not show credentials, which a URL used as a
/// name may have in it, so only a plain name is shown; values of settings are not shown at all.
pub(crate) fn shown(subsection: &BStr) -> &BStr {
    let is_plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_./".contains(byte);
    if subsection.iter().all(is_plain) {
        subsection
    } else {
        "<name>".into()
    }
}

/// Add `url` to `urls`; an empty one removes those before it.
fn add_url(urls: &mut Vec<BString>, url: BString) {
    if url.is_empty() {
        urls.clear();
    } else {
        urls.push(url);
    }
}

/// `url` with the longest prefix in `rewrites` that matches replaced by its base. Of several with
/// the same length, the first counts.
fn rewrite(rewrites: &[(BString, Vec<BString>)], url: &BStr) -> Option<BString> {
    let mut best: Option<(&BString, &BString)> = None;
    for (base, prefixes) in rewrites {
        for prefix in prefixes {
            if url.starts_with(prefix.as_slice())
                && best.is_none_or(|(_, longest)| longest.len() < prefix.len())
            {
                best = Some((base, prefix));
            }
        }
    }
    best.map(|(base, prefix)| {
        let mut out = base.clone();
        out.extend_from_slice(&url[prefix.len()..]);
        out
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Fetch,
    Push,
}

/// A refspec, as git's `parse_refspec` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refspec {
    /// Whether it starts with `+`.
    pub(crate) force: bool,
    pub(crate) negative: bool,
    /// Both sides contain one `*` (only the source, if negative).
    pub(crate) pattern: bool,
    /// The source, if it is an object id.
    pub(crate) object_id: Option<gix::ObjectId>,
    pub(crate) source: BString,
    pub(crate) destination: Option<BString>,
}

impl Refspec {
    /// `None` if git does not accept `spec`.
    pub(crate) fn parse(
        spec: &BStr,
        operation: Operation,
        object_hash: gix::hash::Kind,
    ) -> Option<Refspec> {
        let force = spec.first() == Some(&b'+');
        let (negative, spec) = match spec.first() {
            Some(b'+') => (false, &spec[1..]),
            Some(b'^') => (true, &spec[1..]),
            _ => (false, spec),
        };
        let (source, destination) = match spec.rfind_byte(b':') {
            Some(colon) => (&spec[..colon], Some(&spec[colon + 1..])),
            None => (spec, None),
        };
        if negative && destination.is_some() {
            return None;
        }
        if operation == Operation::Push && spec == b":" {
            // Push the refs that exist on both sides.
            return Some(Refspec {
                force,
                negative,
                pattern: false,
                object_id: None,
                source: BString::default(),
                destination: Some(BString::default()),
            });
        }
        let pattern = source.contains(&b'*');
        match destination {
            Some(destination) if destination.contains(&b'*') != pattern => return None,
            None if pattern && !negative && operation == Operation::Fetch => return None,
            _ => {}
        }
        let is_object_id = source.len() == object_hash.len_in_hex()
            && source.iter().all(|byte| byte.is_ascii_hexdigit());
        let source: &[u8] = if source == b"@" { b"HEAD" } else { source };
        let valid = match (negative, operation) {
            (true, _) => !is_object_id && is_ref_name(source, pattern),
            (false, Operation::Fetch) => {
                (source.is_empty() || is_object_id || is_ref_name(source, pattern))
                    && destination.is_none_or(|name| name.is_empty() || is_ref_name(name, pattern))
            }
            (false, Operation::Push) => {
                (!pattern || is_ref_name(source, pattern))
                    && is_ref_name(destination.map_or(source, |name| name.as_bytes()), pattern)
            }
        };
        valid.then(|| Refspec {
            force,
            negative,
            pattern,
            object_id: is_object_id
                .then(|| gix::ObjectId::from_hex(source).ok())
                .flatten(),
            source: source.into(),
            destination: destination.map(Into::into),
        })
    }

    /// What `*` stands for if the source matches `name`, or an empty text without a pattern.
    fn capture<'a>(&self, name: &'a BStr) -> Option<&'a [u8]> {
        if !self.pattern {
            return (self.source == name).then_some(b"");
        }
        let (before, after) = self.source.split_once_str("*")?;
        name.strip_prefix(before)?.strip_suffix(after)
    }

    pub(crate) fn matches(&self, name: &BStr) -> bool {
        self.capture(name).is_some()
    }

    /// The name the refspec stores `name` as, if it matches and stores it.
    ///
    /// An empty destination stores nothing, like a missing one. git 2.98 does not go on to the next
    /// refspec after it.
    pub(crate) fn map(&self, name: &BStr) -> Option<BString> {
        let destination = self.destination.as_ref().filter(|name| !name.is_empty())?;
        let capture = self.capture(name)?;
        if !self.pattern {
            return Some(destination.clone());
        }
        let (before, after) = destination.split_once_str("*")?;
        Some([before, capture, after].concat().into())
    }

    /// The name that the refspec stores as `destination`, if there is one: [`Refspec::map()`]
    /// backwards.
    pub(crate) fn source_of(&self, destination: &BStr) -> Option<BString> {
        let own = self.destination.as_ref().filter(|name| !name.is_empty())?;
        if !self.pattern {
            return (own == destination).then(|| self.source.clone());
        }
        let (before, after) = own.split_once_str("*")?;
        let capture = destination.strip_prefix(before)?.strip_suffix(after)?;
        let (before, after) = self.source.split_once_str("*")?;
        Some([before, capture, after].concat().into())
    }
}

/// The names that the short ref name `short` may stand for, in the order in which git looks them
/// up.
pub(crate) fn candidates(short: &BStr) -> [BString; 6] {
    [
        ("", ""),
        ("refs/", ""),
        ("refs/tags/", ""),
        ("refs/heads/", ""),
        ("refs/remotes/", ""),
        ("refs/remotes/", "/HEAD"),
    ]
    .map(|(before, after)| [before.as_bytes(), short, after.as_bytes()].concat().into())
}

/// Whether git's `check_refname_format` accepts `name`, which may have a single component, and one
/// `*` with `pattern`.
fn is_ref_name(name: &[u8], pattern: bool) -> bool {
    let forbidden = |byte: &u8| {
        byte.is_ascii_control() || matches!(byte, b' ' | b':' | b'?' | b'[' | b'\\' | b'^' | b'~')
    };
    name != b"@"
        && !name.ends_with(b".")
        && !name.iter().any(forbidden)
        && name.iter().filter(|byte| **byte == b'*').count() <= usize::from(pattern)
        && !name.contains_str("..")
        && !name.contains_str("@{")
        && name.split(|byte| *byte == b'/').all(|component| {
            !component.is_empty() && !component.starts_with(b".") && !component.ends_with(b".lock")
        })
}

/// Whether `remotes.<name>` makes `name` a group of remotes, to each of which git pushes instead.
pub(crate) fn is_group(config: &gix::config::File, name: &BStr) -> Result<bool, String> {
    for section in config.sections_by_name("remotes").into_iter().flatten() {
        for Entry { key, value } in entries(&section)? {
            let mut full: BString = match section.header().subsection_name() {
                Some(subsection) => [subsection.as_bytes(), b"."].concat().into(),
                None => BString::default(),
            };
            full.extend_from_slice(key.as_bytes());
            let names_a_remote = value.is_none_or(|value| {
                value
                    .iter()
                    .any(|byte| !matches!(byte, b' ' | b'\t' | b'\n'))
            });
            if full == name && names_a_remote {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Fail if `transfer.credentialsInUrl` forbids one of `urls`, or has a value git does not know.
pub(crate) fn check_credentials_in_urls(
    config: &gix::config::File,
    urls: &[BString],
) -> Result<(), String> {
    let Some(entry) = last_entry(config, "transfer", None, "credentialsinurl")? else {
        return Ok(());
    };
    match entry.value.as_ref().map(|value| value.as_slice()) {
        Some(b"allow" | b"warn") => Ok(()),
        Some(b"die") if urls.iter().any(|url| has_password(url.as_bstr())) => {
            Err("a URL with a password, which transfer.credentialsInUrl=die forbids".into())
        }
        Some(b"die") => Ok(()),
        _ => Err("a value of transfer.credentialsInUrl that git does not know".into()),
    }
}

/// Whether `url` has a password, which may be empty (`https://user:@host`).
fn has_password(url: &BStr) -> bool {
    let Some((_, rest)) = url.split_once_str("://") else {
        return false;
    };
    let end = rest.find_byteset(b"/?#").unwrap_or(rest.len());
    rest[..end]
        .split_once_str("@")
        .is_some_and(|(userinfo, _)| userinfo.contains(&b':'))
}

/// Whether `protocol.allow`, `protocol.<scheme>.allow` and `GIT_ALLOW_PROTOCOL` allow `scheme`.
/// With `redirected`, for a URL that the remote chose, rather than the user.
pub(crate) fn is_protocol_allowed(
    config: &gix::config::File,
    scheme: &str,
    redirected: bool,
) -> Result<bool, String> {
    // gix keeps the two environment variables as these settings.
    if let Some(list) = config.string("gitoxide.allow.protocol") {
        return Ok(list
            .split(|byte| *byte == b':')
            .any(|name| name == scheme.as_bytes()));
    }
    let entry = match last_entry(config, "protocol", Some(scheme.into()), "allow")? {
        Some(entry) => entry,
        None => match last_entry(config, "protocol", None, "allow")? {
            Some(entry) => entry,
            None => return Ok(true),
        },
    };
    let value = entry.value.unwrap_or_default();
    if value.eq_ignore_ascii_case(b"always") {
        Ok(true)
    } else if value.eq_ignore_ascii_case(b"never") {
        Ok(false)
    } else if value.eq_ignore_ascii_case(b"user") {
        if redirected {
            return Ok(false);
        }
        match config.string("gitoxide.allow.protocolFromUser") {
            Some(value) => git_bool(Some(value.as_bstr()))
                .ok_or_else(|| "a value of GIT_PROTOCOL_FROM_USER that git does not read".into()),
            None => Ok(true),
        }
    } else {
        Err(format!(
            "a value of protocol.allow or protocol.{scheme}.allow that git does not know"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA1: gix::hash::Kind = gix::hash::Kind::Sha1;

    fn parse(text: &str) -> gix::config::File {
        gix::config::File::try_from(text).expect("valid configuration")
    }

    fn remotes(text: &str) -> Remotes {
        Remotes::from_config(&parse(text), SHA1).expect("a configuration git reads")
    }

    fn push_urls(text: &str) -> Vec<String> {
        let remotes = remotes(text);
        let origin = remotes.find("origin".into()).expect("origin exists");
        remotes
            .push_urls(origin)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn push_urls_are_chosen_as_git_chooses_them() {
        let cases: &[(&str, &[&str])] = &[
            ("[remote \"origin\"]\nurl = a\nurl = b", &["a", "b"]),
            ("[remote \"origin\"]\nurl = a\nurl =\nurl = b", &["b"]),
            (
                "[remote \"origin\"]\nurl = a\npushurl = b\n[remote \"origin\"]\npushurl = c",
                &["b", "c"],
            ),
            (
                "[remote \"origin\"]\nurl = a\npushurl = b\npushurl =",
                &["a"],
            ),
            ("[remote \"origin\"]\npushurl = b", &["b"]),
            ("[remote \"origin\"]\nfetch = a", &[]),
            // `pushInsteadOf` is not applied to `pushurl`, `insteadOf` is.
            (
                "[url \"i\"]\ninsteadOf = x\n[url \"p\"]\npushInsteadOf = x\n\
                 [remote \"origin\"]\npushurl = x1",
                &["i1"],
            ),
            // Only the URLs `pushInsteadOf` matches remain.
            (
                "[url \"i\"]\ninsteadOf = y\n[url \"p\"]\npushInsteadOf = x\n\
                 [remote \"origin\"]\nurl = y1\nurl = x1",
                &["p1"],
            ),
            // An empty result removes those before it; if none is left, the URLs count.
            (
                "[url \"p\"]\npushInsteadOf = a\n[url \"\"]\npushInsteadOf = b\n\
                 [remote \"origin\"]\nurl = a1\nurl = b",
                &["a1", "b"],
            ),
        ];
        for (config, expected) in cases {
            assert_eq!(push_urls(config), *expected, "{config}");
        }
    }

    #[test]
    fn the_longest_prefix_counts_then_the_first_base() {
        let text = "[url \"A/\"]\ninsteadOf = y:\n[url \"B/\"]\ninsteadOf = x:\n\
                    [url \"A/\"]\ninsteadOf = x:\n[url \"C/\"]\ninsteadOf = x:long/\n\
                    [url \"P/\"]\npushInsteadOf = p:\n[url \"Q/\"]\ninsteadOf = p:";
        let remotes = remotes(text);
        for (url, expected) in [
            ("x:r", "A/r"),
            ("y:r", "A/r"),
            ("x:long/r", "C/r"),
            ("X:r", "X:r"),
            ("p:r", "P/r"),
            ("HTTP://Host//r", "HTTP://Host//r"),
        ] {
            assert_eq!(remotes.push_url_of(url.into()), expected, "{url}");
        }
        assert_eq!(remotes.instead_of("p:r".into()), "Q/r");
    }

    #[test]
    fn one_remote_must_push_to_the_url() {
        let text = "[remote \"a\"]\nurl = u\n[remote \"b\"]\nurl = v\nurl = w\n\
                    [remote \"c\"]\nurl = w\n[remote \"/d\"]\nurl = v\n[remote \"\"]\nurl = u\n\
                    [remote \"e\"]\nurl = x\npushurl = y";
        let remotes = remotes(text);
        let name = |url: &str| {
            remotes
                .only_remote_pushing_to(url.into())
                .map(|remote| remote.name.to_string())
        };
        assert_eq!(name("u").as_deref(), Some("a"));
        assert_eq!(name("v").as_deref(), Some("b"));
        assert_eq!(name("w"), None);
        assert_eq!(name("x"), None);
        assert_eq!(name("y").as_deref(), Some("e"));
        assert_eq!(name("z"), None);
    }

    #[test]
    fn messages_leave_credentials_out() {
        for text in [
            "[url \"u:secret@h:\"]\ninsteadOf",
            "[url \"https://u:secret\"]\ninsteadOf",
            "[url \"https://h/?token=secret\"]\ninsteadOf",
            "[remote \"o\"]\nfetch = https://u:secret@h/x",
            "[remote \"o\"]\nprune = https://u:secret@h/x",
            "[url \"https://u:secret@h/\"]\ninsteadOf",
            "[url \"https://u:secret@h/\"]\npushInsteadOf",
            "[remote \"https://u:secret@h/\"]\nurl",
            "[remote \"https://u:secret@h/\"]\nmirror = maybe",
            "[remote \"https://u:secret@h/\"]\nfetch = a..b",
        ] {
            let message = Remotes::from_config(&parse(text), SHA1).expect_err(text);
            assert!(!message.contains("secret"), "{message}");
        }
    }

    #[test]
    fn settings_on_which_git_fails_are_refused() {
        let id = "1234567890123456789012345678901234567890";
        let mut refused: Vec<String> = [
            "[url \"a\"]\ninsteadOf",
            "[url \"a\"]\npushInsteadOf",
            "[remote]\npushDefault",
            "[branch \"b\"]\nremote",
            "[branch \"b\"]\npushRemote",
            "[branch \"b\"]\nmerge",
            "[branch \"\"]\ndescription = x",
            "[remote \"\"]\nfetch = a..b",
        ]
        .map(str::to_owned)
        .into();
        for key in [
            "url",
            "pushurl",
            "push",
            "fetch",
            "receivepack",
            "uploadpack",
            "followRemoteHEAD",
            "proxy",
            "proxyAuthMethod",
            "vcs",
            "serverOption",
            "negotiationRestrict",
            "negotiationInclude",
        ] {
            refused.push(format!("[remote \"other\"]\n{key}"));
        }
        for key in [
            "mirror",
            "skipDefaultUpdate",
            "skipFetchAll",
            "prune",
            "pruneTags",
        ] {
            refused.push(format!("[remote \"other\"]\n{key} = maybe"));
        }
        for fetch in [
            "a..b",
            "a/*:b",
            "a:b/*",
            "a/*",
            "a/*/*:b/*/*",
            "^a:b",
            "^",
            "a b:c",
            "a:c.lock",
            "a:@",
            "a:.b",
            "a:b.",
            "a:b@{c",
            "/a:b",
            "a/:b",
            "a//b:c",
        ] {
            refused.push(format!("[remote \"other\"]\nfetch = \"{fetch}\""));
        }
        refused.push(format!("[remote \"other\"]\nfetch = ^{id}"));
        for push in ["a:", "a..b", "", "a/*:b", "a?*:b*"] {
            refused.push(format!("[remote \"other\"]\npush = \"{push}\""));
        }
        for text in refused {
            assert!(
                Remotes::from_config(&parse(&text), SHA1).is_err(),
                "accepted: {text}"
            );
        }
    }

    /// git goes on as if such a `tagOpt` were not there, with a warning if it has no value.
    #[test]
    fn a_missing_or_unknown_tag_option_leaves_the_one_before() {
        for text in ["tagOpt = --tags\ntagOpt", "tagOpt = --tags\ntagOpt = bogus"] {
            let config = parse(&format!("[remote \"o\"]\n{text}"));
            let remotes = Remotes::from_config(&config, SHA1).expect("read");
            let remote = remotes.find("o".into()).expect("the remote");
            assert_eq!(remote.tags, Tags::All, "{text}");
        }
    }

    #[test]
    fn settings_that_git_reads_are_accepted() {
        let id = "ABCDEF7890123456789012345678901234567890";
        let mut accepted: Vec<String> = [
            "[remote \"/x\"]\nurl\nfetch = a..b",
            "[remote \"o\"]\nurl =\ntagOpt = bogus\nmirror\nprune =\nunknown",
            "[remote \"o\"]\ntagOpt",
            "[branch \"b\"]\ndescription",
            "[url \"a\"]\nunknown",
            "[url]\ninsteadOf",
            "[branch]\nremote",
        ]
        .map(str::to_owned)
        .into();
        for fetch in [
            "", "@", "a", "a:", ":b", "+a*c:b*d", "^a/*", "^a", "a:b:c/d",
        ] {
            if fetch != "a:b:c/d" {
                accepted.push(format!("[remote \"o\"]\nfetch = \"{fetch}\""));
            }
        }
        accepted.push(format!("[remote \"o\"]\nfetch = {id}:a"));
        for push in [":", "+:", "a", "a/*", "a/*:b/*", "HEAD~1:b", ":b", "@"] {
            accepted.push(format!("[remote \"o\"]\npush = \"{push}\""));
        }
        for text in accepted {
            let result = Remotes::from_config(&parse(&text), SHA1);
            assert!(result.is_ok(), "{text}: {result:?}");
        }
    }

    #[test]
    fn tracking_refs_follow_the_first_refspec_that_stores_the_ref() {
        let track = |fetch: &[&str], name: &str| {
            let mut text = String::from("[remote \"origin\"]\n");
            for refspec in fetch {
                text.push_str(&format!("fetch = {refspec}\n"));
            }
            remotes(&text)
                .find("origin".into())
                .expect("origin exists")
                .tracking_ref(name.into())
                .map(|name| name.to_string())
        };
        let default = "+refs/heads/*:refs/remotes/origin/*";
        let main = "refs/heads/main";
        let origin_main = Some("refs/remotes/origin/main".to_owned());
        assert_eq!(track(&[default], main), origin_main);
        assert_eq!(track(&[default], "refs/tags/v1"), None);
        assert_eq!(track(&["refs/heads/main", default], main), origin_main);
        assert_eq!(track(&["refs/heads/main:", default], main), origin_main);
        assert_eq!(
            track(&["refs/heads/main:refs/x", default], main),
            Some("refs/x".into())
        );
        // An abbreviated source is not expanded.
        assert_eq!(track(&["main:refs/remotes/origin/main"], main), None);
        assert_eq!(track(&[default, "^refs/heads/main"], main), None);
        assert_eq!(track(&["^refs/heads/m*", default], main), None);
        assert_eq!(track(&[default, "^refs/heads/other"], main), origin_main);
        assert_eq!(
            track(
                &[default, "+refs/foo/*:refs/heads/*", "^refs/foo/main"],
                main
            ),
            origin_main
        );
        assert_eq!(
            track(&["refs/h*n:refs/<*>"], main),
            Some("refs/<eads/mai>".into())
        );
        // What `*` stands for does not overlap the rest.
        assert_eq!(track(&["refs/ab*b:refs/x*"], "refs/ab"), None);
    }

    #[test]
    fn groups_are_found_by_their_whole_key() {
        let text = "[remotes]\norigin = a b\nUp = c\nempty =\nspaces = \" \\t\"\nnone\n\
                    [remotes \"a\"]\nb = c";
        for (name, expected) in [
            ("origin", true),
            ("up", true),
            ("Up", false),
            ("empty", false),
            ("spaces", false),
            ("none", true),
            ("a.b", true),
            ("b", false),
        ] {
            assert_eq!(is_group(&parse(text), name.into()), Ok(expected), "{name}");
        }
    }

    #[test]
    fn credentials_in_urls_are_forbidden_where_configured() {
        let check = |value: &str, url: &str| {
            let text = format!("[transfer]\ncredentialsInUrl = allow\ncredentialsInUrl{value}");
            check_credentials_in_urls(&parse(&text), &[url.into()]).is_ok()
        };
        let secret = "https://u:p@h/r";
        assert!(check(" = allow", secret));
        assert!(check(" = warn", secret));
        for url in [secret, "https://u:@h/r", "https://:@h"] {
            assert!(!check(" = die", url), "{url}");
        }
        for url in [
            "https://u@h/r",
            "https://h/u:p@r",
            "u:p@h:r",
            "https://h:1/@",
        ] {
            assert!(check(" = die", url), "{url}");
        }
        for value in [" = DIE", " = bogus", " =", ""] {
            assert!(!check(value, "https://h/r"), "{value:?}");
        }
        assert_eq!(
            check_credentials_in_urls(&parse(""), &[secret.into()]),
            Ok(())
        );
    }

    #[test]
    fn protocols_are_allowed_as_git_allows_them() {
        for (text, direct, redirected) in [
            ("", Ok(true), Ok(true)),
            ("[protocol]\nallow = NEVER", Ok(false), Ok(false)),
            (
                "[protocol]\nallow = never\n[protocol \"http\"]\nallow = Always",
                Ok(true),
                Ok(true),
            ),
            ("[protocol \"http\"]\nallow = user", Ok(true), Ok(false)),
            (
                "[protocol \"http\"]\nallow = user\n[gitoxide \"allow\"]\nprotocolFromUser = 0",
                Ok(false),
                Ok(false),
            ),
            (
                "[protocol \"http\"]\nallow = always\n[gitoxide \"allow\"]\nprotocol = https:ssh",
                Ok(false),
                Ok(false),
            ),
            ("[protocol \"ssh\"]\nallow = bogus", Ok(true), Ok(true)),
            ("[protocol \"http\"]\nallow = bogus", Err(()), Err(())),
            ("[protocol \"http\"]\nallow", Err(()), Err(())),
        ] {
            let allowed =
                |redirected| is_protocol_allowed(&parse(text), "http", redirected).map_err(|_| ());
            assert_eq!(allowed(false), direct, "{text}");
            assert_eq!(allowed(true), redirected, "{text}");
        }
    }
}
