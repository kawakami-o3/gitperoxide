//! Reflog lines as git writes them.
//!
//! gix 0.91's ref transactions do not write the lines git writes when `HEAD` becomes a symbolic
//! ref or is detached from a branch, nor any line when the old and new values are the same, and
//! do not append to an existing reflog with `core.logAllRefUpdates=false`. Callers therefore
//! update refs through a transaction that writes no reflog, and append the lines here while the
//! ref is locked, before the transaction is committed, as git's files backend does.
//!
//! The committer of a line is resolved here too, as git resolves it. Where none is configured, it
//! is made up from the login and host names. Configured identities that git would change by
//! removing characters are refused. For a commit, which stays in the history, nothing is made up
//! ([`Ident::given()`]).

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice, ByteVec};

use crate::git_config::{entries, git_bool};

/// When a ref's reflog is written: `core.logAllRefUpdates`, as git's `log_ref_setup` reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// `false`, or unset in a bare repository: only existing reflogs are appended to.
    Existing,
    /// `true`, or unset in a repository with a worktree: the reflogs of `HEAD` and of refs
    /// below `refs/heads/`, `refs/remotes/` and `refs/notes/` are created.
    Normal,
    /// `always`: every reflog is created.
    Always,
}

impl Policy {
    /// Read `core.logAllRefUpdates` from `config`, for a repository that is `bare` or not.
    pub(crate) fn from_config(
        config: &gix::config::Snapshot<'_>,
        bare: bool,
    ) -> Result<Policy, String> {
        use gix::refs::store::WriteReflog;

        let key = &gix::config::tree::Core::LOG_ALL_REF_UPDATES;
        match key.try_into_ref_updates(config.try_boolean("core.logAllRefUpdates")) {
            Ok(Some(WriteReflog::Always)) => Ok(Policy::Always),
            Ok(Some(WriteReflog::Normal)) => Ok(Policy::Normal),
            Ok(Some(WriteReflog::Disable)) => Ok(Policy::Existing),
            Ok(None) if bare => Ok(Policy::Existing),
            Ok(None) => Ok(Policy::Normal),
            Err(_) => Err("a value of core.logAllRefUpdates that git does not read".into()),
        }
    }

    /// Whether the reflog of the ref `name` is created if it does not exist, as git's
    /// `log_ref_setup` and `should_autocreate_reflog` decide.
    pub(crate) fn creates(self, name: &BStr) -> bool {
        match self {
            Policy::Existing => false,
            Policy::Always => true,
            Policy::Normal => {
                name == "HEAD"
                    || ["refs/heads/", "refs/remotes/", "refs/notes/"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix.as_bytes()))
            }
        }
    }
}

/// The path of the reflog of the ref `name` in `repo`: refs of the worktree (`HEAD`, other names
/// outside `refs/`, and `refs/bisect/`, `refs/worktree/` and `refs/rewritten/`) have it in the
/// worktree's git directory, others in the common directory.
pub(crate) fn path(repo: &gix::Repository, name: &BStr) -> Result<PathBuf, String> {
    Ok(logs(repo, name).join(native(name)?))
}

/// The directory `logs` that the reflog of the ref `name` is in.
pub(crate) fn logs(repo: &gix::Repository, name: &BStr) -> PathBuf {
    ref_base(repo, name).join("logs")
}

/// The loose ref file of `name`.
pub(crate) fn ref_path(repo: &gix::Repository, name: &BStr) -> Result<PathBuf, String> {
    Ok(ref_base(repo, name).join(native(name)?))
}

/// The directory that the ref `name` and its reflog are below: the worktree's git directory for
/// refs of each worktree, the common directory for others.
pub(crate) fn ref_base<'a>(repo: &'a gix::Repository, name: &BStr) -> &'a Path {
    let per_worktree = !name.starts_with(b"refs/")
        || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()));
    if per_worktree {
        repo.git_dir()
    } else {
        repo.common_dir()
    }
}

/// `name` as a path of the platform.
fn native(name: &BStr) -> Result<std::borrow::Cow<'_, Path>, String> {
    gix::path::from_bstr(name).map_err(|err| format!("the ref name {name}: {err}"))
}

/// Check the place of the reflog of `name` below the directory `logs`, and return whether the
/// reflog exists.
///
/// Every directory from `logs` down to the reflog that exists must be a directory, and the
/// reflog, if it exists, a regular file. git fails on some of the other states, and removes
/// empty directories at the reflog's path, so they are refused instead of being told apart.
pub(crate) fn check_place(logs: &Path, name: &BStr) -> Result<bool, String> {
    let mut dir = logs.to_owned();
    let components: Vec<&[u8]> = name.split_str("/").collect();
    let (file, parents) = components
        .split_last()
        .expect("split gives one part at least");
    let inspect = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot inspect {}: {err}", path.display())),
    };
    for part in std::iter::once(&b""[..]).chain(parents.iter().copied()) {
        if !part.is_empty() {
            dir.push(native(part.as_bstr())?);
        }
        match inspect(&dir)? {
            None => return Ok(false),
            Some(metadata) if metadata.is_dir() => {}
            Some(_) => {
                return Err(format!(
                    "{} is not a directory, where git keeps the reflog of {name}",
                    dir.display()
                ));
            }
        }
    }
    let file = dir.join(native(file.as_bstr())?);
    match inspect(&file)? {
        None => Ok(false),
        Some(metadata) if metadata.is_file() => Ok(true),
        Some(_) => Err(format!(
            "{} is not a regular file, where git keeps the reflog of {name}",
            file.display()
        )),
    }
}

/// The values of the identity keys of the configuration, as git reads them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct IdentityConfig {
    user_name: Option<BString>,
    user_email: Option<BString>,
    committer_name: Option<BString>,
    committer_email: Option<BString>,
    author_name: Option<BString>,
    author_email: Option<BString>,
    /// `user.useConfigOnly`.
    config_only: bool,
    /// Whether any of `user.email`, `author.email` and `committer.email` is set, which keeps git
    /// from reading `EMAIL`.
    email_given: bool,
}

impl IdentityConfig {
    /// Read the identity keys from every section of `config`, as git does: the last value of a
    /// key counts. A key without a value (`[user] name`) makes git fail as it reads the
    /// configuration, whatever the command does, so it is refused wherever it is.
    ///
    /// Sections that gix makes from environment variables, such as `GIT_COMMITTER_NAME`, are
    /// left out: the environment is read separately.
    pub(crate) fn from_config(config: &gix::config::File) -> Result<IdentityConfig, String> {
        let mut identity = IdentityConfig::default();
        for section in config.sections() {
            if section.meta().source == gix::config::Source::EnvOverride
                || section.header().subsection_name().is_some()
            {
                continue;
            }
            let section_name = section.header().name().to_ascii_lowercase();
            let section_name = section_name.as_bstr();
            if !["user", "author", "committer"]
                .iter()
                .any(|name| section_name == name)
            {
                continue;
            }
            if let Some(entry) = entries(&section)?
                .iter()
                .find(|entry| entry.value.is_none() && ["name", "email"].contains(&&*entry.key))
            {
                return Err(format!(
                    "{section_name}.{} without a value, on which git fails",
                    entry.key
                ));
            }
            let body = section.body();
            if section_name == "user" {
                // git reads every value of it as a boolean, and fails on one that is not.
                for value in body.values("useConfigOnly") {
                    if git_bool(Some(value.as_bstr())).is_none() {
                        return Err(format!(
                            "a value of user.useConfigOnly that git does not read: {value}"
                        ));
                    }
                }
                if let Some(entry) = entries(&section)?
                    .iter()
                    .rfind(|entry| entry.key == "useconfigonly")
                {
                    let value = entry.value.as_ref().map(|value| value.as_bstr());
                    identity.config_only = git_bool(value) == Some(true);
                }
            }
            for key in ["name", "email"] {
                if !body.contains_value_name(key) {
                    continue;
                }
                let last = body.values(key).last().cloned();
                if key == "email" {
                    identity.email_given = true;
                }
                match (section_name.as_bytes(), key) {
                    (b"user", "name") => identity.user_name = last,
                    (b"user", "email") => identity.user_email = last,
                    (b"committer", "name") => identity.committer_name = last,
                    (b"committer", "email") => identity.committer_email = last,
                    (b"author", "name") => identity.author_name = last,
                    (b"author", "email") => identity.author_email = last,
                    _ => {}
                }
            }
        }
        Ok(identity)
    }
}

/// Whose identity it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Author,
    Committer,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Author => "author",
            Role::Committer => "committer",
        }
    }
}

/// What the environment and the configuration say about an identity, checked.
struct Given {
    name: Option<BString>,
    email: Option<BString>,
    date: Option<BString>,
}

/// The committer of reflog lines, or the author or committer of a commit: name, e-mail and, if
/// `GIT_COMMITTER_DATE` or `GIT_AUTHOR_DATE` gives it, the date as `<seconds> <±hhmm>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ident {
    name: BString,
    email: BString,
    date: Option<BString>,
}

impl Ident {
    /// Resolve the committer from the environment of the process and from `identity`, as git's
    /// `git_committer_info` does.
    ///
    /// A name that is not given is the login name, and an e-mail address that is not given is
    /// `<login name>@<host name>`. git takes the name from the user's full name and the host from
    /// `/etc/mailname` or DNS; no network is used here.
    pub(crate) fn resolve(identity: &IdentityConfig) -> Result<Ident, String> {
        Ident::resolve_with(identity, &|name| std::env::var_os(name), &system_names)
    }

    /// [`Ident::resolve`] with the environment variables that `env` gives, and the login and
    /// host names that `names` gives.
    fn resolve_with(
        identity: &IdentityConfig,
        env: &dyn Fn(&str) -> Option<OsString>,
        names: &dyn Fn() -> (BString, BString),
    ) -> Result<Ident, String> {
        let given = Given::read(Role::Committer, identity, true, env)?;
        let name = given
            .name
            .unwrap_or_else(|| without_crud(names().0.as_bstr()));
        let email = given.email.unwrap_or_else(|| {
            let (mut email, host) = names();
            email.push_byte(b'@');
            email.push_str(host);
            without_crud(email.as_bstr())
        });
        Ok(Ident {
            name,
            email,
            date: given.date,
        })
    }

    /// The author or committer of a commit, made at `time` unless the environment gives a date.
    ///
    /// Where neither the environment nor the configuration has a name or an e-mail address, this
    /// fails: git may make them up from the login and host names, and they would stay in the
    /// history.
    pub(crate) fn given(
        role: Role,
        identity: &IdentityConfig,
        time: &BStr,
    ) -> Result<Ident, String> {
        Ident::given_with(role, identity, time, &|name| std::env::var_os(name))
    }

    fn given_with(
        role: Role,
        identity: &IdentityConfig,
        time: &BStr,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Ident, String> {
        // `EMAIL` counts as made up with `user.useConfigOnly`.
        let given = Given::read(role, identity, !identity.config_only, env)?;
        let require = |value: Option<BString>, what: &str, key: &str| {
            let role = role.name();
            let value = value.ok_or_else(|| {
                format!("no {role} {what} is configured, as by {role}.{key} or user.{key}")
            })?;
            if value.to_str().is_err() {
                return Err(format!("the {role} {what} '{value}', which is not UTF-8"));
            }
            Ok(value)
        };
        Ok(Ident {
            name: require(given.name, "name", "name")?,
            email: require(given.email, "e-mail address", "email")?,
            date: Some(given.date.unwrap_or_else(|| time.to_owned())),
        })
    }

    /// Use `time` ([`now()`]) as the date, unless the environment gave one.
    pub(crate) fn set_time(&mut self, time: &BStr) {
        self.date.get_or_insert_with(|| time.to_owned());
    }
}

impl Given {
    /// Read the identity of `role` as git reads it, with the environment variable `EMAIL` if
    /// `use_email` says so.
    fn read(
        role: Role,
        identity: &IdentityConfig,
        use_email: bool,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Given, String> {
        let (own_name, own_email, prefix) = match role {
            Role::Author => (&identity.author_name, &identity.author_email, "GIT_AUTHOR"),
            Role::Committer => (
                &identity.committer_name,
                &identity.committer_email,
                "GIT_COMMITTER",
            ),
        };
        let var = |name: &str| -> Result<Option<BString>, String> {
            env(name)
                .map(|value| {
                    gix::path::os_string_into_bstring(value)
                        .map_err(|_| format!("{name} that is not valid UTF-8"))
                })
                .transpose()
        };
        let non_empty = |value: &Option<BString>| value.clone().filter(|value| !value.is_empty());
        // What is configured counts before what is made up, also if it is empty, which is refused
        // below.
        let configured = |own: &Option<BString>, user: &Option<BString>| {
            non_empty(own)
                .or_else(|| user.clone())
                .or_else(|| own.clone())
        };
        let name = match var(&format!("{prefix}_NAME"))? {
            Some(name) => Some(name),
            None => configured(own_name, &identity.user_name),
        };
        let email = match var(&format!("{prefix}_EMAIL"))? {
            Some(email) => Some(email),
            None => match configured(own_email, &identity.user_email) {
                None if use_email && !identity.email_given => non_empty(&var("EMAIL")?),
                email => email,
            },
        };
        for (value, what) in [(&name, "name"), (&email, "e-mail")] {
            if let Some(value) = value {
                check_ident_part(value.as_bstr(), role, what)?;
            }
        }
        let date = var(&format!("{prefix}_DATE"))?
            .map(|date| {
                parse_date(date.as_bstr()).ok_or_else(|| {
                    format!("{prefix}_DATE={date}: only the form @<seconds> <+hhmm> is supported")
                })
            })
            .transpose()?;
        Ok(Given { name, email, date })
    }
}

/// The current time with the offset of the local time zone, as `<seconds> <±hhmm>`.
pub(crate) fn now() -> BString {
    format_time(gix::date::Time::now_local_or_utc())
}

impl Ident {
    /// `Name <email> <seconds> <±hhmm>`, with the date of the environment or the current time and
    /// offset of the local time zone.
    pub(crate) fn signature(&self) -> BString {
        let date = self.date.clone().unwrap_or_else(now);
        let mut out = self.name.clone();
        out.push_str(" <");
        out.push_str(&self.email);
        out.push_str("> ");
        out.push_str(&date);
        out
    }
}

/// The login name of the user running this process, and the host name.
fn system_names() -> (BString, BString) {
    let login = whoami::username_os()
        .ok()
        .and_then(|name| gix::path::os_string_into_bstring(name).ok())
        .filter(|name| !without_crud(name.as_bstr()).is_empty())
        .unwrap_or_else(|| "unknown".into());
    let host = whoami::hostname()
        .ok()
        .filter(|name| !name.is_empty())
        .map_or_else(|| "(none)".into(), BString::from);
    (login, host)
}

/// Whether git removes `byte` from the ends of a name or an e-mail address.
fn is_crud(byte: &u8) -> bool {
    *byte <= 0x20 || b",:;<>\"\\'".contains(byte)
}

/// `value` as git writes a name or an e-mail address: without the characters it removes.
fn without_crud(value: &BStr) -> BString {
    let start = value.iter().position(|byte| !is_crud(byte));
    let end = value.iter().rposition(|byte| !is_crud(byte));
    let (Some(start), Some(end)) = (start, end) else {
        return BString::default();
    };
    let mut kept = BString::from(&value[start..=end]);
    kept.retain(|byte| !matches!(byte, b'<' | b'>' | b'\n'));
    kept
}

/// Refuse a name or e-mail that git would write otherwise: empty, with a character git removes
/// at either end (bytes up to 0x20 and `,:;<>"\'`), or with `<`, `>` or a line feed in it.
fn check_ident_part(value: &BStr, role: Role, what: &str) -> Result<(), String> {
    let role = role.name();
    if value.is_empty() {
        return Err(format!("an empty {role} {what}"));
    }
    if value.first().is_some_and(is_crud) || value.last().is_some_and(is_crud) {
        return Err(format!(
            "the {role} {what} '{value}', from whose ends git removes characters"
        ));
    }
    if value.contains(&b'<') || value.contains(&b'>') || value.contains(&b'\n') {
        return Err(format!(
            "the {role} {what} '{value}', from which git removes characters"
        ));
    }
    Ok(())
}

/// Read `GIT_COMMITTER_DATE` or `GIT_AUTHOR_DATE` of the form `@<seconds> <±hhmm>` and return
/// `<seconds> <±hhmm>`.
///
/// The seconds are decimal without leading zeros (`0` itself is accepted) and at most
/// `i64::MAX`. The offset has four digits, minutes below 60, and is not `-0000`. git reads other
/// forms as dates that it may change or fail on, and writes such forms as they are, so other
/// forms are not accepted.
pub(crate) fn parse_date(value: &BStr) -> Option<BString> {
    let rest = value.strip_prefix(b"@")?;
    let (seconds, offset) = rest.split_once_str(" ")?;
    let decimal = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    if !decimal(seconds) || (seconds.len() > 1 && seconds[0] == b'0') {
        return None;
    }
    seconds.to_str().ok()?.parse::<i64>().ok()?;
    let (sign, digits) = offset.split_first()?;
    if !matches!(sign, b'+' | b'-') || digits.len() != 4 || !decimal(digits) {
        return None;
    }
    if digits[2] >= b'6' || (*sign == b'-' && digits == b"0000") {
        return None;
    }
    Some(rest.into())
}

/// `<seconds> <±hhmm>` of `time`.
fn format_time(time: gix::date::Time) -> BString {
    let sign = if time.offset < 0 { '-' } else { '+' };
    let offset = time.offset.unsigned_abs();
    format!(
        "{} {sign}{:02}{:02}",
        time.seconds,
        offset / 3600,
        (offset % 3600) / 60
    )
    .into()
}

/// The reflog line `<old> <new> <committer>\t<message>\n`, with the message's whitespace
/// collapsed as git's `copy_reflog_msg` does. An empty message has no tab.
pub(crate) fn line(old: &gix::oid, new: &gix::oid, committer: &Ident, message: &BStr) -> BString {
    let mut out = BString::from(format!("{} {} ", old.to_hex(), new.to_hex()));
    out.push_str(committer.signature());
    let message = collapse_whitespace(message);
    if !message.is_empty() {
        out.push_byte(b'\t');
        out.push_str(message);
    }
    out.push_byte(b'\n');
    out
}

fn collapse_whitespace(message: &BStr) -> BString {
    let mut out = BString::default();
    let mut was_space = true;
    for &byte in message.iter() {
        let space = byte.is_ascii_whitespace() || byte == 0x0b;
        if was_space && space {
            continue;
        }
        was_space = space;
        out.push_byte(if space { b' ' } else { byte });
    }
    while out.last() == Some(&b' ') {
        out.pop();
    }
    out
}

/// Append `line` to the reflog at `path` with a single write. With `create`, the reflog and its
/// directories are created if they do not exist; otherwise nothing is written to a reflog that
/// does not exist. Return whether the line was written.
pub(crate) fn append(path: &Path, create: bool, line: &[u8]) -> std::io::Result<bool> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true);
    if create {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        options.create(true);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(err) if !create && err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let written = file.write(line)?;
    if written != line.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "the reflog line was written in part",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(config: &str) -> Result<IdentityConfig, String> {
        let file: gix::config::File = config.parse().expect("valid configuration");
        IdentityConfig::from_config(&file)
    }

    fn committer(config: &str, env: &[(&str, &str)]) -> Result<Ident, String> {
        let identity = identity(config)?;
        let env: Vec<(String, OsString)> = env
            .iter()
            .map(|(name, value)| (name.to_string(), OsString::from(value)))
            .collect();
        let var = |name: &str| {
            env.iter()
                .find(|(var, _)| var == name)
                .map(|(_, value)| value.clone())
        };
        Ident::resolve_with(&identity, &var, &|| ("login".into(), "host".into()))
    }

    fn name_and_email(config: &str, env: &[(&str, &str)]) -> Result<(String, String), String> {
        committer(config, env).map(|c| (c.name.to_string(), c.email.to_string()))
    }

    fn pair(name: &str, email: &str) -> Result<(String, String), String> {
        Ok((name.to_owned(), email.to_owned()))
    }

    #[test]
    fn dates_of_the_canonical_form_are_written_without_the_at() {
        for (input, output) in [
            ("@0 +0000", "0 +0000"),
            ("@1 -1259", "1 -1259"),
            ("@1700000000 +9959", "1700000000 +9959"),
            ("@1700000000 +0900", "1700000000 +0900"),
            ("@9223372036854775807 +0000", "9223372036854775807 +0000"),
        ] {
            assert_eq!(
                parse_date(input.into()),
                Some(BString::from(output)),
                "{input}"
            );
        }
    }

    #[test]
    fn dates_of_other_forms_are_refused() {
        for input in [
            "",
            "1700000000 +0000",
            "@1700000000",
            "@1700000000 0000",
            "@1700000000 +000",
            "@1700000000 +00000",
            "@1700000000 +0060",
            "@1700000000 -0000",
            "@1700000000  +0000",
            "@1700000000 +0000 ",
            " @1700000000 +0000",
            "@01700000000 +0000",
            "@00 +0000",
            "@-1 +0000",
            "@+1 +0000",
            "@1.5 +0000",
            "@ +0000",
            "@9223372036854775808 +0000",
            "@18446744073709551614 +0000",
            "@18446744073709551615 +0000",
            "@1700000000 +09:00",
            "@1700000000 Z",
            "Thu, 01 Jan 1970 00:00:00 +0000",
        ] {
            assert_eq!(parse_date(input.into()), None, "{input:?}");
        }
    }

    #[test]
    fn times_are_formatted_with_their_offset() {
        let time = |seconds, offset| gix::date::Time { seconds, offset };
        assert_eq!(format_time(time(1700000000, 0)), "1700000000 +0000");
        assert_eq!(format_time(time(1, 9 * 3600)), "1 +0900");
        assert_eq!(format_time(time(1, -(5 * 3600 + 30 * 60))), "1 -0530");
    }

    #[test]
    fn the_committer_comes_from_the_environment_then_committer_then_user() {
        let config = "[user]\n\tname = U\n\temail = u@x\n[committer]\n\tname = C\n\temail = c@x\n";
        assert_eq!(name_and_email(config, &[]), pair("C", "c@x"));
        assert_eq!(
            name_and_email(
                config,
                &[("GIT_COMMITTER_NAME", "E"), ("GIT_COMMITTER_EMAIL", "e@x")]
            ),
            pair("E", "e@x")
        );
        assert_eq!(
            name_and_email("[user]\n\tname = U\n\temail = u@x\n", &[]),
            pair("U", "u@x")
        );
        // An empty `committer.*` falls back to `user.*`.
        assert_eq!(
            name_and_email(
                "[user]\n\tname = U\n\temail = u@x\n[committer]\n\tname =\n\temail =\n",
                &[]
            ),
            pair("U", "u@x")
        );
        // The last value counts.
        assert_eq!(
            name_and_email(
                "[user]\n\tname = A\n\temail = a@x\n[user]\n\tname = B\n",
                &[]
            ),
            pair("B", "a@x")
        );
        // Sections with a subsection are other keys.
        assert_eq!(
            name_and_email("[user \"x\"]\n\tname = U\n\temail = u@x\n", &[]),
            pair("login", "login@host")
        );
    }

    #[test]
    fn email_is_read_only_without_any_email_key() {
        assert_eq!(
            name_and_email("[user]\n\tname = U\n", &[("EMAIL", "env@x")]),
            pair("U", "env@x")
        );
        // git writes an empty address here, with only the author's configured.
        assert_eq!(
            name_and_email(
                "[user]\n\tname = U\n[author]\n\temail = a@x\n",
                &[("EMAIL", "env@x")]
            ),
            pair("U", "login@host")
        );
        for config in [
            "[user]\n\tname = U\n\temail =\n",
            "[user]\n\tname = U\n[committer]\n\temail =\n",
        ] {
            assert!(
                name_and_email(config, &[("EMAIL", "env@x")]).is_err(),
                "{config:?}"
            );
        }
    }

    /// The author and the committer of a commit, or why there is none.
    fn of_commit(config: &str, env: &[(&str, &str)]) -> [Result<String, String>; 2] {
        let identity = identity(config).expect("readable identities");
        let var = |name: &str| {
            env.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| OsString::from(value))
        };
        [Role::Author, Role::Committer].map(|role| {
            Ident::given_with(role, &identity, "5 +0000".into(), &var)
                .map(|ident| ident.signature().to_string())
        })
    }

    #[test]
    fn identities_of_commits_are_read_from_their_own_settings_first() {
        let both = |value: &str| [Ok(value.to_owned()), Ok(value.to_owned())];
        let user = "[user]\n\tname = U\n\temail = u@x\n";
        assert_eq!(of_commit(user, &[]), both("U <u@x> 5 +0000"));
        let config = format!(
            "{user}[author]\n\tname = A\n\temail = a@x\n[committer]\n\tname = C\n\temail =\n"
        );
        assert_eq!(
            of_commit(&config, &[]),
            [Ok("A <a@x> 5 +0000".into()), Ok("C <u@x> 5 +0000".into())]
        );
        let env = [
            ("GIT_AUTHOR_NAME", "E"),
            ("GIT_COMMITTER_EMAIL", "e@x"),
            ("GIT_AUTHOR_DATE", "@7 +0100"),
            ("GIT_COMMITTER_DATE", "@8 -0100"),
        ];
        assert_eq!(
            of_commit(&config, &env),
            [Ok("E <a@x> 7 +0100".into()), Ok("C <e@x> 8 -0100".into())]
        );
    }

    #[test]
    fn identities_of_commits_are_not_made_up() {
        let fails =
            |config: &str, env: &[(&str, &str)]| of_commit(config, env).map(|ident| ident.is_err());
        assert_eq!(fails("", &[]), [true, true]);
        assert_eq!(fails("[user]\n\tname = U\n", &[]), [true, true]);
        assert_eq!(fails("[user]\n\temail = u@x\n", &[]), [true, true]);
        assert_eq!(
            fails("[author]\n\tname = A\n\temail = a@x\n", &[]),
            [false, true]
        );
        // `EMAIL` counts only without any e-mail key, and not with `user.useConfigOnly`.
        let env = [("EMAIL", "env@x")];
        assert_eq!(fails("[user]\n\tname = U\n", &env), [false, false]);
        for more in ["useConfigOnly", "useConfigOnly = true"] {
            let config = format!("[user]\n\tname = U\n\t{more}\n");
            assert_eq!(fails(&config, &env), [true, true], "{more}");
        }
        let config = "[user]\n\tname = U\n\tuseConfigOnly\n\tuseConfigOnly = no\n";
        assert_eq!(fails(config, &env), [false, false]);
        let config = "[user]\n\tname = U\n[author]\n\temail = a@x\n";
        assert_eq!(fails(config, &env), [false, true]);
        let user = "[user]\n\tname = U\n\temail = u@x\n";
        for (name, value) in [
            ("GIT_AUTHOR_NAME", ""),
            ("GIT_AUTHOR_EMAIL", "<a@x>"),
            ("GIT_AUTHOR_DATE", "yesterday"),
        ] {
            assert_eq!(fails(user, &[(name, value)]), [true, false], "{name}");
        }
    }

    #[test]
    fn missing_identities_are_made_up_and_empty_ones_refused() {
        assert_eq!(name_and_email("", &[]), pair("login", "login@host"));
        assert_eq!(
            name_and_email("[user]\n\tname = U\n", &[("EMAIL", "")]),
            pair("U", "login@host")
        );
        assert_eq!(
            name_and_email("[user]\n\temail = u@x\n", &[]),
            pair("login", "u@x")
        );
        let config = "[user]\n\tname = U\n\temail = u@x\n";
        assert!(name_and_email(config, &[("GIT_COMMITTER_NAME", "")]).is_err());
        assert!(name_and_email(config, &[("GIT_COMMITTER_EMAIL", "")]).is_err());
        assert!(name_and_email("[user]\n\tname =\n\temail = u@x\n", &[]).is_err());
        assert!(name_and_email("[committer]\n\tname =\n[user]\n\temail = u@x\n", &[]).is_err());
    }

    #[test]
    fn made_up_identities_have_no_characters_that_git_removes() {
        let identity = IdentityConfig::default();
        let names = || (" a<b>\n, ".into(), "host.".into());
        let made_up = Ident::resolve_with(&identity, &|_| None, &names).expect("a committer");
        assert_eq!(made_up.name, "ab");
        assert_eq!(made_up.email, "ab, @host.");
    }

    #[test]
    fn the_system_has_names() {
        let (login, host) = system_names();
        assert!(!login.is_empty() && !host.is_empty());
    }

    #[test]
    fn identities_that_git_changes_are_refused() {
        for name in [
            " U", "U ", "U\t", ".U", "U.", ",U", "U:", ";U", "<U", "U>", "\"U", "U\\", "'U", "A<B",
            "A>B", "A\nB", "\u{1}U",
        ] {
            let result = name_and_email("", &[("GIT_COMMITTER_NAME", name), ("EMAIL", "e@x")]);
            if name.starts_with('.') || name.ends_with('.') {
                // git keeps dots.
                assert!(result.is_ok(), "{name:?}");
            } else {
                assert!(result.is_err(), "{name:?}");
            }
        }
        assert!(
            name_and_email("", &[("GIT_COMMITTER_NAME", "A B\u{7f}"), ("EMAIL", "e@x")]).is_ok()
        );
        assert!(name_and_email("", &[("GIT_COMMITTER_NAME", "A"), ("EMAIL", "<e@x>")]).is_err());
    }

    #[test]
    fn keys_without_a_value_are_refused_wherever_they_are() {
        for config in [
            "[user]\n\tname\n",
            "[user]\n\temail\n",
            "[author]\n\tname\n",
            "[author]\n\temail\n",
            "[committer]\n\tname\n",
            "[committer]\n\temail\n",
            "[user]\n\tname\n\tname = x\n",
            "[user]\n\tname = x\n\tname\n",
            "[USER]\n\tNAME\n",
        ] {
            assert!(identity(config).is_err(), "{config:?}");
        }
        assert!(identity("[user]\n\tname =\n[other]\n\tname\n").is_ok());
        assert!(identity("[user \"x\"]\n\tname\n").is_ok());
    }

    #[test]
    fn values_of_use_config_only_that_git_does_not_read_are_refused() {
        for config in [
            "[user]\n\tuseConfigOnly = maybe\n",
            "[user]\n\tuseConfigOnly = 3000000000\n",
            "[user]\n\tuseConfigOnly = 2g\n",
            "[USER]\n\tuseconfigonly = maybe\n\tuseConfigOnly = true\n",
        ] {
            assert!(identity(config).is_err(), "{config:?}");
        }
        for config in [
            "[user]\n\tuseConfigOnly\n",
            "[user]\n\tuseConfigOnly =\n",
            "[user]\n\tuseConfigOnly = yes\n",
            "[user]\n\tuseConfigOnly = false\n",
            "[user]\n\tuseConfigOnly = 2147483647\n",
            "[user]\n\tuseConfigOnly = 1k\n",
            "[author]\n\tuseConfigOnly = maybe\n",
        ] {
            assert!(identity(config).is_ok(), "{config:?}");
        }
    }

    #[test]
    fn dates_of_the_environment_are_used_and_checked() {
        let config = "[user]\n\tname = U\n\temail = u@x\n";
        let with_date =
            committer(config, &[("GIT_COMMITTER_DATE", "@1700000000 +0900")]).expect("a committer");
        assert_eq!(with_date.signature(), "U <u@x> 1700000000 +0900");
        assert!(committer(config, &[("GIT_COMMITTER_DATE", "1700000000 +0900")]).is_err());
        assert!(committer(config, &[("GIT_COMMITTER_DATE", "")]).is_err());
    }

    #[test]
    fn lines_have_the_form_git_writes() {
        let committer = Ident {
            name: "C".into(),
            email: "c@x".into(),
            date: Some("1700000000 +0000".into()),
        };
        let old = gix::ObjectId::null(gix::hash::Kind::Sha1);
        let new = gix::ObjectId::empty_tree(gix::hash::Kind::Sha1);
        assert_eq!(
            line(
                &old,
                &new,
                &committer,
                "checkout: moving from main to feature".into()
            ),
            format!(
                "{} {} C <c@x> 1700000000 +0000\tcheckout: moving from main to feature\n",
                old, new
            )
        );
        assert_eq!(
            line(&old, &new, &committer, "  a \t\n b  ".into()),
            format!("{old} {new} C <c@x> 1700000000 +0000\ta b\n")
        );
        assert_eq!(
            line(&old, &new, &committer, "".into()),
            format!("{old} {new} C <c@x> 1700000000 +0000\n")
        );
    }

    #[test]
    fn reflogs_are_created_as_log_ref_setup_decides() {
        let creates = |policy: Policy, name: &str| policy.creates(name.into());
        for name in [
            "HEAD",
            "refs/heads/main",
            "refs/remotes/origin/main",
            "refs/notes/commits",
        ] {
            assert!(creates(Policy::Normal, name), "{name}");
            assert!(creates(Policy::Always, name), "{name}");
            assert!(!creates(Policy::Existing, name), "{name}");
        }
        for name in ["refs/tags/v1", "refs/stash", "ORIG_HEAD", "refs/headsx"] {
            assert!(!creates(Policy::Normal, name), "{name}");
            assert!(creates(Policy::Always, name), "{name}");
            assert!(!creates(Policy::Existing, name), "{name}");
        }
    }

    #[test]
    fn places_of_reflogs_are_checked() {
        let dir = scratch("places");
        let logs = dir.join("logs");
        assert_eq!(check_place(&logs, "HEAD".into()), Ok(false));
        std::fs::create_dir(&logs).expect("create logs");
        assert_eq!(check_place(&logs, "HEAD".into()), Ok(false));
        assert_eq!(check_place(&logs, "refs/heads/a".into()), Ok(false));
        std::fs::write(logs.join("HEAD"), "").expect("write");
        assert_eq!(check_place(&logs, "HEAD".into()), Ok(true));
        std::fs::create_dir_all(logs.join("refs/heads/a")).expect("create");
        assert!(check_place(&logs, "refs/heads/a".into()).is_err());
        std::fs::write(logs.join("refs/x"), "").expect("write");
        assert!(check_place(&logs, "refs/x/y".into()).is_err());
        let file_logs = dir.join("file");
        std::fs::write(&file_logs, "").expect("write");
        assert!(check_place(&file_logs, "HEAD".into()).is_err());
        std::fs::remove_dir_all(&dir).expect("remove the temporary directory");
    }

    #[test]
    fn lines_are_appended_to_existing_reflogs_or_created() {
        let dir = scratch("append");
        let path = dir.join("logs/refs/heads/a");
        assert!(!append(&path, false, b"one\n").expect("append"));
        assert!(!path.exists());
        assert!(append(&path, true, b"one\n").expect("append"));
        assert!(append(&path, false, b"two\n").expect("append"));
        assert_eq!(std::fs::read(&path).expect("read"), b"one\ntwo\n");
        std::fs::remove_dir_all(&dir).expect("remove the temporary directory");
    }

    /// A new empty directory, named after `name`, below the temporary directory.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gitperoxide-reflog-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("remove the old temporary directory");
        }
        std::fs::create_dir_all(&dir).expect("create the temporary directory");
        dir
    }
}
