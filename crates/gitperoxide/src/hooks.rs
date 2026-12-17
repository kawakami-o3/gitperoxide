//! Finding the hooks git would run. gitperoxide does not run them, so an operation refuses a
//! repository that has one, unless the caller chooses to go on without it.

use std::path::PathBuf;

use gix::bstr::{BString, ByteSlice};

use crate::git_config::{entries, git_bool};

/// Whether git 2.56 would run a hook for `event`: an executable file in the hooks directory, or
/// one of the configuration (`hook.<name>.event`).
pub(crate) fn exists(repo: &gix::Repository, event: &str) -> Result<bool, String> {
    let snapshot = repo.config_snapshot();
    Ok(is_configured(snapshot.plumbing(), event)? || has_file(repo, &snapshot, event)?)
}

fn has_file(
    repo: &gix::Repository,
    config: &gix::config::Snapshot<'_>,
    event: &str,
) -> Result<bool, String> {
    let dir = match config.trusted_path("core.hooksPath") {
        // A relative path starts at the top of the worktree, where git runs hooks.
        Ok(Some(path)) => repo.workdir().unwrap_or(repo.git_dir()).join(path),
        Ok(None) => repo.common_dir().join("hooks"),
        Err(_) => return Err("a core.hooksPath that cannot be read".into()),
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
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                metadata.is_file()
            }
        })
    }))
}

#[derive(Default)]
struct Configured {
    name: BString,
    runs_for_event: bool,
    disabled: bool,
}

/// Whether a hook of the configuration is enabled for `event`. One without a command counts too:
/// git fails on it.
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
            match entry.key.as_str() {
                // An empty value removes the events before it.
                "event" if value.is_empty() => hook.runs_for_event = false,
                "event" => hook.runs_for_event |= value == event,
                "enabled" => {
                    if let Some(enabled) = git_bool(Some(value.as_bstr())) {
                        hook.disabled = !enabled;
                    }
                }
                _ => {}
            }
        }
    }
    // `hook.<event>.enabled=false` turns off the hooks of the configuration for the event.
    let event_is_disabled = hooks.iter().any(|hook| hook.name == event && hook.disabled);
    Ok(!event_is_disabled
        && hooks
            .iter()
            .any(|hook| hook.runs_for_event && !hook.disabled))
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
            ("[hook \"x\"]\n\tevent = pre-push\n".to_owned(), false),
            (
                "[hook \"x\"]\n\tevent = reference-transaction\n".to_owned(),
                true,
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
            (format!("{hook}[hook \"y\"]\n\tenabled = false\n"), true),
        ] {
            assert_eq!(configured(&text), Ok(expected), "{text}");
        }
        assert!(configured("[hook \"x\"]\n\tother\n").is_err());
        assert_eq!(configured("[hook]\n\tjobs\n"), Ok(false));
    }
}
