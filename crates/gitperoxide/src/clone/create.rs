//! Creating the repository: its files, templates and configuration.

use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::sec::Trust;

use super::Error;
use super::destination::Destination;
use crate::git_config::last_entry;
use crate::redact;
use crate::ref_update::BoxError;
use crate::remote_config::Remotes;

/// Create a repository in the empty `.git` of `destination`, and open it. Its `HEAD` is to be set.
pub(super) fn repository(
    destination: &mut Destination,
    options: &gix::open::Options,
) -> Result<gix::Repository, Error> {
    // With `.git` made before, gix cannot take over one that another program made. Creating a bare
    // repository reads no configuration, so it does not fail half-way because of that.
    gix::create::into(
        destination.git_dir(),
        gix::create::Kind::Bare,
        gix::create::Options {
            object_hash: Some(gix::hash::Kind::Sha1),
            ..Default::default()
        },
    )
    .map_err(create_error)?;
    // gix wants an empty directory, so this cannot be done before.
    destination.mark().map_err(create_error)?;
    edit_config(destination, |config| {
        let mut core = config.section_mut("core", None)?;
        core.set("bare", "false")?;
        // Where the user sets this, it applies here too.
        core.remove("logallrefupdates");
        Ok(())
    })?;
    open(destination, options)
}

/// Open the repository in `destination`, with the configuration that `options` let gix read.
pub(super) fn open(
    destination: &Destination,
    options: &gix::open::Options,
) -> Result<gix::Repository, Error> {
    // This leaves out the variables of the environment that name the parts of a repository, such as
    // GIT_WORK_TREE and GIT_INDEX_FILE: git sets them for hooks, where they mean another one.
    destination.check()?;
    let repo = options
        .clone_without_trust()
        .with_trust(Trust::Full)
        .open(destination.directory())
        .map_err(create_error)?;
    if is_in_place(&repo, destination).map_err(|err| Error::Create(err.into()))? {
        Ok(crate::lookup::current(&repo))
    } else {
        Err(Error::Unsupported(
            "a setting that puts the worktree, or files of the repository, elsewhere".into(),
        ))
    }
}

/// Whether all that a clone writes to is below the directory.
fn is_in_place(repo: &gix::Repository, destination: &Destination) -> std::io::Result<bool> {
    // gix composes Unicode characters in the path on macOS, so the paths are not compared as given.
    let same = |one: &Path, other: &Path| -> std::io::Result<bool> {
        Ok(std::fs::canonicalize(one)? == std::fs::canonicalize(other)?)
    };
    let git_dir = destination.git_dir();
    let in_git_dir = |file: &Path| file.parent().map_or(Ok(false), |dir| same(dir, &git_dir));
    let Some(workdir) = repo.workdir() else {
        return Ok(false);
    };
    let Ok(shallow_file) = repo.shallow_file() else {
        return Ok(false);
    };
    Ok(same(workdir, destination.directory())?
        && same(repo.git_dir(), &git_dir)?
        && same(repo.common_dir(), &git_dir)?
        && same(repo.objects.store_ref().path(), &git_dir.join("objects"))?
        && in_git_dir(&repo.index_path())?
        && in_git_dir(&shallow_file)?
        && repo.refs.namespace.is_none())
}

/// Change the configuration file of the repository.
pub(super) fn edit_config(
    destination: &Destination,
    edit: impl FnOnce(&mut gix::config::File) -> gix::Result<()>,
) -> Result<(), Error> {
    destination.check()?;
    let path = destination.git_dir().join("config");
    let mut config =
        gix::config::File::from_path_no_includes(path.clone(), gix::config::Source::Local)
            .map_err(create_error)?;
    edit(&mut config).map_err(create_error)?;
    // Nobody else uses the repository before it is complete.
    std::fs::write(path, config.to_bstring()).map_err(create_error)
}

fn create_error(err: impl Into<BoxError>) -> Error {
    Error::Create(redact::error(err))
}

/// The name for the remote: `clone.defaultRemoteName`, or `origin`.
pub(super) fn remote_name(config: &gix::config::File) -> Result<BString, Error> {
    let Some(entry) =
        last_entry(config, "clone", None, "defaultremotename").map_err(Error::Unsupported)?
    else {
        return Ok("origin".into());
    };
    let name = entry.value.ok_or_else(|| {
        Error::Unsupported("clone.defaultRemoteName without a value, on which git fails".to_owned())
    })?;
    let tracking = [b"refs/remotes/", name.as_bytes(), b"/any"].concat();
    if gix::refs::FullName::try_from(BString::from(tracking)).is_err() {
        return Err(Error::Unsupported(
            "a clone.defaultRemoteName that cannot name a remote".into(),
        ));
    }
    Ok(name)
}

/// Write the settings that a clone of `url` has before it connects.
pub(super) fn configure(
    repo: &gix::Repository,
    destination: &Destination,
    name: &BStr,
    url: &BStr,
) -> Result<(), Error> {
    let snapshot = repo.config_snapshot();
    let is_set = |key: &str| -> Result<bool, Error> {
        let entry = last_entry(snapshot.plumbing(), "core", None, key);
        Ok(entry.map_err(Error::Unsupported)?.is_some())
    };
    let logs_unset = !is_set("logallrefupdates")?;
    // Without this, a repository with a symbolic link could not be checked out where there is no
    // Git for Windows, which sets it for the whole system.
    let symlinks_unset = cfg!(not(unix)) && !is_set("symlinks")?;
    edit_config(destination, |config| {
        let mut core = config.section_mut("core", None)?;
        if logs_unset {
            core.push("logallrefupdates", "true")?;
        }
        if symlinks_unset {
            core.push("symlinks", "false")?;
        }
        let mut remote = config.new_section("remote", Some(name.to_owned()))?;
        remote.push("url", url)?;
        let refspec = [b"+refs/heads/*:refs/remotes/", name.as_bytes(), b"/*"].concat();
        remote.push("fetch", refspec.as_bstr())?;
        Ok(())
    })
}

/// Fail unless `url` is the only one of the remote `name`. Another one in the configuration of the
/// user would be connected to instead, with credentials that are meant for `url`.
///
/// The configuration of the user can have a `remote.<name>.url`, which git and gix do not take for
/// an error.
pub(super) fn check_only_url(repo: &gix::Repository, name: &BStr, url: &BStr) -> Result<(), Error> {
    let snapshot = repo.config_snapshot();
    let remotes = Remotes::from_config(snapshot.plumbing(), repo.object_hash())
        .map_err(Error::Unsupported)?;
    match remotes.find(name) {
        Some(remote) if remote.urls == [url] => Ok(()),
        _ => Err(Error::Unsupported(
            "another URL that the configuration has for a remote of the same name".into(),
        )),
    }
}

/// Make the repository, which has no objects, one with the object format `format`.
pub(super) fn set_object_format(
    destination: &Destination,
    format: gix::hash::Kind,
) -> Result<(), Error> {
    edit_config(destination, |config| {
        config
            .section_mut("core", None)?
            .set("repositoryformatversion", "1")?;
        config
            .new_section("extensions", None)?
            .push("objectformat", format.to_string().as_str())?;
        Ok(())
    })
}

/// Make `branch` (a short name) one that pulls from the branch of the same name of `remote`.
pub(super) fn configure_branch(
    destination: &Destination,
    branch: &BStr,
    remote: &BStr,
    rebase: bool,
) -> Result<(), Error> {
    edit_config(destination, |config| {
        let mut section = config.new_section("branch", Some(branch.to_owned()))?;
        section.push("remote", remote)?;
        let merge = [b"refs/heads/", branch.as_bytes()].concat();
        section.push("merge", merge.as_bstr())?;
        if rebase {
            section.push("rebase", "true")?;
        }
        Ok(())
    })
}

/// Whether `branch.autoSetupRebase` asks for `branch.<name>.rebase` where a branch pulls from a
/// remote.
pub(super) fn sets_up_rebase(config: &gix::config::File) -> Result<bool, Error> {
    let entry =
        last_entry(config, "branch", None, "autosetuprebase").map_err(Error::Unsupported)?;
    let Some(entry) = entry else {
        return Ok(false);
    };
    match entry.value.as_ref().map(|value| value.as_slice()) {
        Some(b"never" | b"local") => Ok(false),
        Some(b"remote" | b"always") => Ok(true),
        _ => Err(Error::Unsupported(
            "a value of branch.autoSetupRebase that git does not know".into(),
        )),
    }
}

/// What a template must not have at its top, as it would change what the repository is.
const NOT_IN_TEMPLATES: [&str; 12] = [
    "commondir",
    "config",
    "config.worktree",
    "head",
    "index",
    "logs",
    "modules",
    "objects",
    "packed-refs",
    "refs",
    "shallow",
    "worktrees",
];

/// Where a template is configured, replace the samples that gix puts into a new repository by it.
pub(super) fn apply_template(
    repo: &gix::Repository,
    destination: &Destination,
) -> Result<(), Error> {
    let Some(template) = template(repo)? else {
        return Ok(());
    };
    let git_dir = destination.git_dir();
    for dir in ["hooks", "info"] {
        std::fs::remove_dir_all(git_dir.join(dir)).map_err(create_error)?;
    }
    std::fs::remove_file(git_dir.join("description")).map_err(create_error)?;
    let Template::Directory(template) = template else {
        return Ok(());
    };
    // git warns about a directory that cannot be read, and goes on.
    let Ok(entries) = std::fs::read_dir(&template) else {
        return Ok(());
    };
    copy_entries(entries, &git_dir, true)
}

enum Template {
    Nothing,
    Directory(PathBuf),
}

fn template(repo: &gix::Repository) -> Result<Option<Template>, Error> {
    let directory = |path: PathBuf| {
        Some(if path.as_os_str().is_empty() {
            Template::Nothing
        } else {
            Template::Directory(path)
        })
    };
    if let Some(path) = std::env::var_os("GIT_TEMPLATE_DIR") {
        return Ok(directory(path.into()));
    }
    let snapshot = repo.config_snapshot();
    let entry = last_entry(snapshot.plumbing(), "init", None, "templatedir");
    let Some(entry) = entry.map_err(Error::Unsupported)? else {
        return Ok(None);
    };
    match entry.value {
        None => Err(Error::Unsupported(
            "init.templateDir without a value, on which git fails".into(),
        )),
        Some(value) if value.is_empty() => Ok(Some(Template::Nothing)),
        Some(_) => match snapshot.trusted_path("init.templateDir") {
            Ok(Some(path)) if !path.is_optional() || path.exists() => {
                Ok(directory(path.to_path_buf()))
            }
            _ => Err(Error::Unsupported(
                "an init.templateDir that cannot be read".into(),
            )),
        },
    }
}

/// Copy `entries` into the directory `to`, as git copies templates: without those whose name
/// starts with a dot.
fn copy_entries(entries: std::fs::ReadDir, to: &Path, top: bool) -> Result<(), Error> {
    for entry in entries {
        let entry = entry.map_err(create_error)?;
        let name = entry.file_name();
        let shown = name.to_string_lossy();
        if shown.starts_with('.') {
            continue;
        }
        // Windows ignores dots and spaces at the end of a name.
        let plain = shown.trim_end_matches(['.', ' ']).to_lowercase();
        if top && NOT_IN_TEMPLATES.contains(&plain.as_str()) {
            return Err(Error::Unsupported(format!("a template with '{shown}'")));
        }
        let from = entry.path();
        let to = to.join(&name);
        let kind = entry.file_type().map_err(create_error)?;
        if kind.is_dir() {
            std::fs::create_dir_all(&to).map_err(create_error)?;
            copy_entries(std::fs::read_dir(&from).map_err(create_error)?, &to, false)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::fs::read_link(&from)
                .and_then(|target| std::os::unix::fs::symlink(target, &to))
                .map_err(create_error)?;
            #[cfg(not(unix))]
            return Err(Error::Unsupported(format!(
                "the symbolic link '{shown}' in a template"
            )));
        } else if kind.is_file() {
            copy_file(&from, &to).map_err(create_error)?;
        }
    }
    Ok(())
}

/// Copy a file with the permissions that the umask gives a new one, executable if `from` is.
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let executable = source.metadata()?.permissions().mode() & 0o111 != 0;
        options.mode(if executable { 0o777 } else { 0o666 });
    }
    std::io::copy(&mut source, &mut options.open(to)?)?;
    Ok(())
}
