//! Finding the hooks git would run. gitperoxide does not run them, so an operation refuses a
//! repository that has one, unless the caller chooses to go on without it.

use std::path::PathBuf;

use gix::bstr::{BStr, BString, ByteSlice};

use crate::git_config::{entries, git_bool, last_entry};

/// Whether git 2.56 would run a hook for `event`: an executable file in the hooks directory, or
/// one of the configuration (`hook.<name>.event`).
///
/// The error tells why this cannot be known, or on which setting git fails when it looks for hooks.
pub(crate) fn exists(repo: &gix::Repository, event: &str) -> Result<bool, String> {
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    check_includes(config)?;
    Ok(is_configured(config, event)? || has_file(repo, config, event)?)
}

/// Fail if git would run a hook for one of `events`, naming the first of them, or if [`exists()`]
/// cannot tell.
pub(crate) fn refuse(repo: &gix::Repository, events: &[&str]) -> Result<(), String> {
    for event in events {
        if exists(repo, event)? {
            return Err(format!("a {event} hook, which is not run"));
        }
    }
    Ok(())
}

/// Refuse `includeIf.worktree:<path>.path`, which git reads since 2.56 and gix does not: the file
/// may have hooks, or tell where they are.
fn check_includes(config: &gix::config::File) -> Result<(), String> {
    let by_worktree = config
        .sections_by_name("includeIf")
        .into_iter()
        .flatten()
        .filter_map(|section| section.header().subsection_name())
        .any(|condition| {
            condition.starts_with(b"worktree:") || condition.starts_with(b"worktree/i:")
        });
    if by_worktree {
        return Err(
            "hooks with includeIf.worktree:<path>.path, which is not read and may lead to hooks"
                .into(),
        );
    }
    Ok(())
}

fn has_file(
    repo: &gix::Repository,
    config: &gix::config::File,
    event: &str,
) -> Result<bool, String> {
    let default = || repo.common_dir().join("hooks");
    // A relative path starts at the top of the worktree, where git runs hooks.
    let top = repo.workdir().unwrap_or(repo.git_dir());
    let dir = match last_entry(config, "core", None, "hookspath")? {
        None => default(),
        Some(entry) => {
            let value = entry
                .value
                .ok_or("core.hooksPath without a value, on which git fails")?;
            match value.strip_prefix(b":(optional)") {
                Some(b"") => default(),
                Some(path) => {
                    let dir = top.join(interpolate(path.as_bstr())?);
                    match std::fs::metadata(&dir) {
                        Ok(_) => dir,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => default(),
                        Err(_) => {
                            return Err("a core.hooksPath that cannot be examined, on which git \
                                        fails"
                                .into());
                        }
                    }
                }
                // git looks in no directory of the repository then.
                None if value.is_empty() => return Ok(false),
                None => top.join(interpolate(value.as_bstr())?),
            }
        }
    };
    let path = dir.join(event);
    let mut candidates = vec![path.clone()];
    if cfg!(windows) {
        let mut with_extension = path.into_os_string();
        with_extension.push(".exe");
        candidates.push(PathBuf::from(with_extension));
    }
    Ok(candidates.iter().any(|path| {
        std::fs::metadata(path).is_ok_and(|metadata| {
            // git asks whether the user may execute the file. A file that only others may execute
            // counts here too, which refuses more than git runs, and so does a directory, which git
            // finds and fails to run.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                true
            }
        })
    }))
}

/// The path that git reads from the value `path` of `core.hooksPath`.
fn interpolate(path: &BStr) -> Result<PathBuf, String> {
    use gix::config::path::interpolate;

    if path.starts_with(b"%(prefix)/") {
        return Err(
            "a core.hooksPath below %(prefix), where git is installed, which is not known".into(),
        );
    }
    // After `~` or `~user`, git appends the rest as it is, where gix would take what follows a
    // second slash for an absolute path.
    let mut path = path.to_owned();
    if path.starts_with(b"~")
        && let Some(slash) = path.find_byte(b'/')
    {
        while path.get(slash + 1) == Some(&b'/') {
            path.remove(slash + 1);
        }
    }
    gix::config::Path::from(std::borrow::Cow::Owned(path))
        .interpolate(interpolate::Context {
            home_dir: gix::path::env::home_dir().as_deref(),
            home_for_user: Some(interpolate::home_for_user),
            ..Default::default()
        })
        .map_err(|_| "a core.hooksPath that cannot be read".into())
}

#[derive(Default)]
struct Configured {
    name: BString,
    events: Vec<BString>,
    has_command: bool,
    is_parallel: bool,
    disabled: bool,
}

/// Whether a hook of the configuration is enabled for `event`. Fails for settings of any hook
/// on which git fails, except for names of hooks that are also names of events.
fn is_configured(config: &gix::config::File, event: &str) -> Result<bool, String> {
    let mut hooks: Vec<Configured> = Vec::new();
    for section in config.sections_by_name("hook").into_iter().flatten() {
        let Some(name) = section.header().subsection_name() else {
            continue;
        };
        for entry in entries(&section)? {
            let Some(value) = entry.value else {
                return Err("a setting of hook.<name> without a value, on which git fails".into());
            };
            let index = match hooks.iter().position(|hook| hook.name == name) {
                Some(index) => index,
                None => {
                    hooks.push(Configured {
                        name: name.to_owned(),
                        ..Default::default()
                    });
                    hooks.len() - 1
                }
            };
            let hook = &mut hooks[index];
            let boolean = || git_bool(Some(value.as_bstr()));
            match entry.key.as_str() {
                // An empty value removes the events before it.
                "event" if value.is_empty() => hook.events.clear(),
                "event" => hook.events.push(value),
                "command" => hook.has_command = true,
                "parallel" => hook.is_parallel = boolean().unwrap_or(hook.is_parallel),
                "enabled" => hook.disabled = boolean().map_or(hook.disabled, |enabled| !enabled),
                _ => {}
            }
        }
    }
    if hooks
        .iter()
        .any(|hook| !hook.events.is_empty() && !hook.disabled && !hook.has_command)
    {
        return Err("a hook.<name>.event without hook.<name>.command, on which git fails".into());
    }
    // `hook.<event>.enabled=false` turns off the hooks of the configuration for the event, unless
    // other settings make it the name of a hook.
    let event_is_disabled = hooks.iter().any(|hook| {
        hook.name == event
            && hook.disabled
            && !hook.has_command
            && !hook.is_parallel
            && hook.events.is_empty()
    });
    Ok(!event_is_disabled
        && hooks
            .iter()
            .any(|hook| !hook.disabled && hook.events.iter().any(|name| name == event)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(text: &str) -> Result<bool, String> {
        let config: gix::config::File = text.parse().expect("valid configuration");
        is_configured(&config, "reference-transaction")
    }

    #[test]
    fn hooks_of_the_configuration_are_found_as_git_finds_them() {
        let hook = "[hook \"x\"]\n\tcommand = c\n\tevent = reference-transaction\n";
        for (text, expected) in [
            (String::new(), false),
            (hook.to_owned(), true),
            (
                "[hook \"x\"]\n\tevent = pre-push\n\tcommand = c\n".to_owned(),
                false,
            ),
            (format!("{hook}\tevent = pre-push\n"), true),
            (format!("{hook}\tevent =\n"), false),
            (format!("{hook}\tenabled = false\n"), false),
            (
                format!("{hook}\tenabled = false\n\tenabled = maybe\n"),
                false,
            ),
            (format!("{hook}\tenabled = false\n\tenabled = true\n"), true),
            (
                format!("{hook}[hook \"reference-transaction\"]\n\tenabled = false\n"),
                false,
            ),
            (
                format!("{hook}[hook \"reference-transaction\"]\n\tenabled = false\n\tjobs = 2\n"),
                false,
            ),
            // With these, it is the name of a hook.
            (
                format!("{hook}[hook \"reference-transaction\"]\n\tenabled = no\n\tcommand = c\n"),
                true,
            ),
            (
                format!("{hook}[hook \"reference-transaction\"]\n\tenabled = no\n\tparallel = 1\n"),
                true,
            ),
            (
                format!("{hook}[hook \"reference-transaction\"]\n\tenabled = no\n\tparallel = 0\n"),
                false,
            ),
            (
                "[hook \"x\"]\n\tevent = e\n\tenabled = 0\n".to_owned(),
                false,
            ),
            ("[hook \"x\"]\n\tevent = e\n\tevent =\n".to_owned(), false),
            (format!("{hook}[hook \"y\"]\n\tenabled = false\n"), true),
        ] {
            assert_eq!(configured(&text), Ok(expected), "{text}");
        }
        for text in [
            "[hook \"x\"]\n\tother\n",
            "[hook \"x\"]\n\tevent = reference-transaction\n",
            "[hook \"x\"]\n\tevent = pre-push\n",
        ] {
            assert!(configured(text).is_err(), "{text}");
        }
        assert_eq!(configured("[hook]\n\tjobs\n"), Ok(false));
    }

    #[test]
    fn paths_below_the_home_directory_may_have_several_slashes() {
        let home = gix::path::env::home_dir().expect("a home directory");
        for path in ["~/hooks", "~//hooks", "~///hooks"] {
            assert_eq!(interpolate(path.into()), Ok(home.join("hooks")), "{path}");
        }
        assert_eq!(interpolate("a//b".into()), Ok(PathBuf::from("a//b")));
        assert!(interpolate("%(prefix)/hooks".into()).is_err());
    }
}
