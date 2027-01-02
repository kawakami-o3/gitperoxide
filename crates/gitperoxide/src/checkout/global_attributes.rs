//! The system and global attribute files: which of them git reads, making gix read the same, and
//! refusing what git and gix read differently.
//!
//! The global file is always located here, by git's rules, and handed to gix as an absolute
//! `core.attributesFile` in a copy of the repository in memory ([`apply()`]), since gix resolves
//! some settings to other files. [`apply_excludes()`] does the same for the global ignore file.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf, Prefix};

use gix::bstr::{BStr, BString, ByteSlice};

use super::Error;
use super::convert::{
    content_problem, global_attribute_problem, size_problem, system_attribute_problem,
};
use super::engine::is_absent;
use crate::git_config::{entries, git_bool};

/// The prefix of a path in the configuration that is ignored if nothing is there.
const OPTIONAL: &[u8] = b":(optional)";

/// The system attribute files of git installed with the usual prefixes. Which git is used, and
/// so which of them applies, is not known without running it.
const SYSTEM_FILES: &[&str] = &[
    "/etc/gitattributes",
    "/usr/local/etc/gitattributes",
    "/opt/homebrew/etc/gitattributes",
];

/// The most symbolic links followed in one path.
const MAX_LINKS: usize = 40;

/// A file that git reads for every repository of a user.
struct Global {
    /// The setting of its path, as written and as a key of the section `core`.
    setting: &'static str,
    key: &'static str,
    /// Its name in git's directory if there is no setting.
    name: &'static str,
    /// What errors call it.
    what: &'static str,
}

const ATTRIBUTES: Global = Global {
    setting: "core.attributesFile",
    key: "attributesfile",
    name: "attributes",
    what: "the attribute file",
};

const EXCLUDES: Global = Global {
    setting: "core.excludesFile",
    key: "excludesfile",
    name: "ignore",
    what: "the file with rules for ignored files",
};

/// The environment variables, as far as the options that a repository was opened with let them
/// be read.
struct Environment<'a> {
    var: &'a dyn Fn(&str) -> Option<OsString>,
    is_dir: &'a dyn Fn(&Path) -> bool,
    windows: bool,
    permissions: gix::open::permissions::Environment,
}

impl Environment<'_> {
    /// The home directory as git finds it: `HOME`, which Git for Windows sets from other
    /// variables if it is missing. `None` if there is none or the options do not allow it.
    fn home(&self) -> Option<PathBuf> {
        if self.permissions.home != gix::sec::Permission::Allow {
            return None;
        }
        let home = (self.var)("HOME").or_else(|| {
            if !self.windows {
                return None;
            }
            let share = (self.var)("HOMEDRIVE").and_then(|mut drive| {
                drive.push((self.var)("HOMEPATH")?);
                Some(drive)
            });
            share
                .filter(|share| (self.is_dir)(Path::new(share)))
                .or_else(|| (self.var)("USERPROFILE"))
        })?;
        // git appends to the value, so that an empty one stands for the root.
        Some(if home.is_empty() {
            PathBuf::from("/")
        } else {
            home.into()
        })
    }

    /// The file `name` that git reads without a setting of its path.
    fn default_file(&self, name: &str) -> Option<PathBuf> {
        let base = match (self.var)("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            Some(base) => {
                if self.permissions.xdg_config_home != gix::sec::Permission::Allow {
                    return None;
                }
                PathBuf::from(base)
            }
            None => self.home()?.join(".config"),
        };
        Some(base.join("git").join(name))
    }

    /// What `GIT_ATTR_NOSYSTEM` says, if it is set. git fails on a value that is no boolean.
    fn no_system(&self) -> Result<Option<bool>, Error> {
        if self.permissions.git_prefix != gix::sec::Permission::Allow {
            return Ok(None);
        }
        let Some(value) = (self.var)("GIT_ATTR_NOSYSTEM") else {
            return Ok(None);
        };
        let text = value.to_string_lossy();
        match git_bool(Some(text.as_ref().into())) {
            Some(on) => Ok(Some(on)),
            None => Err(Error::Unsupported(format!(
                "GIT_ATTR_NOSYSTEM={text} in the environment, on which git fails"
            ))),
        }
    }
}

/// Call `f` with the environment of the process.
fn with_environment<T>(repo: &gix::Repository, f: impl FnOnce(&Environment<'_>) -> T) -> T {
    f(&Environment {
        var: &|name| std::env::var_os(name),
        is_dir: &Path::is_dir,
        windows: cfg!(windows),
        permissions: repo.open_options().permissions.env,
    })
}

/// A copy of `repo` in memory whose `core.attributesFile` is the global attribute file that git
/// reads, as an absolute path, so that gix reads the same. Where git reads none, it is a path
/// where nothing can be.
pub(crate) fn apply(repo: &gix::Repository) -> Result<gix::Repository, Error> {
    with_path(repo, &ATTRIBUTES, locate(repo)?)
}

/// As [`apply()`], for `core.excludesFile` and the global ignore file, whose path is returned too.
pub(crate) fn apply_excludes(repo: &gix::Repository) -> Result<(gix::Repository, PathBuf), Error> {
    let file = locate_file(repo, &EXCLUDES, true)?;
    Ok((with_path(repo, &EXCLUDES, file.clone())?, file))
}

fn with_path(
    repo: &gix::Repository,
    global: &Global,
    file: PathBuf,
) -> Result<gix::Repository, Error> {
    let value = gix::path::into_bstr(file)
        .map_err(Error::boxed(Error::Attributes))?
        .into_owned();
    let mut repo = repo.clone();
    let mut config = repo.config_snapshot_mut();
    config
        .set_raw_value(global.setting, value.as_bstr())
        .map_err(Error::boxed(Error::Attributes))?;
    config.commit().map_err(Error::boxed(Error::Attributes))?;
    Ok(repo)
}

/// The absolute path of the global attribute file that git reads, or a path where nothing can be.
fn locate(repo: &gix::Repository) -> Result<PathBuf, Error> {
    let use_default = repo.open_options().permissions.attributes.git;
    locate_file(repo, &ATTRIBUTES, use_default)
}

/// As [`locate()`], for `global`. The default file is considered only with `use_default`.
fn locate_file(
    repo: &gix::Repository,
    global: &Global,
    use_default: bool,
) -> Result<PathBuf, Error> {
    let base = repo.workdir().unwrap_or(repo.git_dir());
    let base = std::path::absolute(base).map_err(Error::Worktree)?;
    let mut configured = Vec::new();
    for section in repo
        .config_snapshot()
        .plumbing()
        .sections_by_name("core")
        .into_iter()
        .flatten()
        .filter(|section| section.header().subsection_name().is_none())
    {
        configured.extend(
            entries(&section)
                .map_err(Error::Unsupported)?
                .into_iter()
                .filter(|entry| entry.key == global.key)
                .map(|entry| entry.value),
        );
    }
    let file = with_environment(repo, |environment| {
        choose(global, &configured, &base, use_default, environment)
    })?;
    // `HEAD` is a file, so nothing is ever below it.
    file.map_or_else(
        || std::path::absolute(repo.git_dir().join("HEAD").join("none")).map_err(Error::Worktree),
        Ok,
    )
}

/// The file `global` that git reads with the values `configured` of its setting, in order, in a
/// worktree at `base`, if it reads one. The default file is considered only with `use_default`.
fn choose(
    global: &Global,
    configured: &[Option<BString>],
    base: &Path,
    use_default: bool,
    environment: &Environment<'_>,
) -> Result<Option<PathBuf>, Error> {
    let mut chosen = None;
    // git fails on a value that it cannot expand wherever it is, so every value is read.
    for value in configured {
        let Some(value) = value else {
            return Err(Error::Unsupported(format!(
                "{} without a value, on which git fails",
                global.setting
            )));
        };
        let (path, optional) = match value.strip_prefix(OPTIONAL) {
            Some(path) => (path.as_bstr(), true),
            None => (value.as_bstr(), false),
        };
        // An empty path is one where nothing is.
        let file = if path.is_empty() {
            None
        } else {
            Some(base.join(expand(global, path, value.as_bstr(), environment)?))
        };
        chosen = if optional && !exists(global, file.as_deref())? {
            None
        } else {
            Some(file)
        };
    }
    Ok(match chosen {
        Some(file) => file,
        None if use_default => environment
            .default_file(global.name)
            .map(|file| base.join(file)),
        None => None,
    })
}

/// Whether something is at `file`, which git tells from any error but `ENOENT`, where it fails.
fn exists(global: &Global, file: Option<&Path>) -> Result<bool, Error> {
    let Some(file) = file else {
        return Ok(false);
    };
    match std::fs::metadata(file) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(unreadable(global, file, &err)),
    }
}

/// The error for the file `global` at `path` that cannot be read.
fn unreadable(global: &Global, path: &Path, err: &std::io::Error) -> Error {
    Error::Worktree(std::io::Error::new(
        err.kind(),
        format!("{} {}: {err}", global.what, path.display()),
    ))
}

/// Expand `~/` and `~user/` in `path`, the path of the value `shown` of the setting of `global`.
/// `%(prefix)/` stands for the prefix git is installed with, which is not known.
fn expand(
    global: &Global,
    path: &BStr,
    shown: &BStr,
    environment: &Environment<'_>,
) -> Result<PathBuf, Error> {
    let mut path = path.to_owned();
    if path.starts_with(b"~") {
        // Joining what follows a second slash would replace the home directory.
        while let Some(at) = path.find_byte(b'/') {
            if path.get(at + 1) != Some(&b'/') {
                break;
            }
            path.remove(at);
        }
    }
    let home = environment.home();
    gix::config::Path::from(path)
        .interpolate(gix::config::path::interpolate::Context {
            git_install_dir: None,
            home_dir: home.as_deref(),
            home_for_user: Some(gix::config::path::interpolate::home_for_user),
        })
        .map_err(|_| {
            Error::Unsupported(format!(
                "{}={shown}, which gitperoxide cannot locate",
                global.setting
            ))
        })
}

/// How a system or global attribute file is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    /// git and gix both read it: refused only if they read its content differently.
    Applied,
    /// Only one of them may read it: refused if it may change what is written.
    Uncertain,
}

/// Refuse system and global attribute files with which git may convert files that gix does not,
/// or the other way round.
///
/// The global file is refused if git reads its content in another way than gix. So is the system
/// file of Git for Windows, where gix reads it. Every other system file, which git may read or
/// not depending on where it is installed, is refused if it assigns attributes that may change
/// what is written ([`global_attribute_problem`]). Files that the options the repository was
/// opened with leave out are not looked at.
pub(crate) fn check(repo: &gix::Repository) -> Result<(), Error> {
    check_with(repo, &global_attribute_problem)
}

/// Refuse a system attribute file that git may read, but gix does not, or the other way round, if
/// it may change how files are merged: with the attributes `merge` and `conflict-marker-size`, and
/// with `diff` where it decides that a file is binary, which changes the similarity of renamed
/// files. `has_binary` tells whether a diff driver has the setting `binary`. [`check()`] refuses
/// the other attributes that matter.
pub(crate) fn check_for_merge(
    repo: &gix::Repository,
    has_binary: &dyn Fn(&BStr) -> bool,
) -> Result<(), Error> {
    check_with(repo, &|data| merge_problem(data, has_binary))
}

fn merge_problem(data: &[u8], has_binary: &dyn Fn(&BStr) -> bool) -> Option<String> {
    use gix::attrs::StateRef;

    let is_harmless = |name: &str, state: StateRef<'_>| match (name, state) {
        ("merge" | "conflict-marker-size", _) => false,
        ("diff", StateRef::Value(driver)) => !has_binary(driver.as_bstr()),
        ("diff", _) => false,
        _ => true,
    };
    system_attribute_problem(data, &is_harmless)
}

/// Refuse the files that git and gix read differently, also the one of the repository, and those
/// that only one of them may read if `problem` finds one in their content.
fn check_with(
    repo: &gix::Repository,
    problem: &dyn Fn(&[u8]) -> Option<String>,
) -> Result<(), Error> {
    let global = locate(repo)?;
    check_file(&global, Use::Applied, problem)?;
    // Linked worktrees use the file of the repository they belong to.
    let info = repo.common_dir().join("info").join("attributes");
    check_file(&info, Use::Applied, problem)?;
    let read: Vec<PathBuf> = apply(repo)?
        .attribute_global_paths()
        .map_err(Error::boxed(Error::Attributes))?
        .into_iter()
        .filter(|path| *path != global)
        .collect();
    let permissions = repo.open_options().permissions.attributes;
    if !permissions.system && !permissions.git_binary {
        return Ok(());
    }
    let no_system = with_environment(repo, |environment| environment.no_system())?;
    // Where Git for Windows has its file, whatever `GIT_ATTR_NOSYSTEM` says.
    let installed = if cfg!(windows) && permissions.system {
        gix::attrs::Source::System.storage_location(&mut |_| None)
    } else {
        None
    };
    for (path, how) in system_files(
        cfg!(windows),
        permissions.system,
        no_system,
        installed,
        read,
    ) {
        check_file(&path, how, problem)?;
    }
    Ok(())
}

/// The system attribute files to check. `read` are those that gix reads, `allowed` tells whether
/// the options allow system files, `no_system` is `GIT_ATTR_NOSYSTEM`, and `installed` the file of
/// Git for Windows.
fn system_files(
    windows: bool,
    allowed: bool,
    no_system: Option<bool>,
    installed: Option<PathBuf>,
    read: Vec<PathBuf>,
) -> Vec<(PathBuf, Use)> {
    let applied =
        |path: &PathBuf| windows && no_system.is_none() && Some(path) == installed.as_ref();
    let mut files: Vec<(PathBuf, Use)> = read
        .into_iter()
        .map(|path| {
            let how = if applied(&path) {
                Use::Applied
            } else {
                Use::Uncertain
            };
            (path, how)
        })
        .collect();
    // git reads one of these, and gix takes `GIT_ATTR_NOSYSTEM=0` as if it were 1.
    if allowed && no_system != Some(true) {
        let others: Vec<PathBuf> = if windows {
            installed.into_iter().collect()
        } else {
            SYSTEM_FILES.iter().map(PathBuf::from).collect()
        };
        for other in others {
            if !files.iter().any(|(path, _)| *path == other) {
                files.push((other, Use::Uncertain));
            }
        }
    }
    files
}

/// Refuse the attribute file at `path` as `how` says. git follows symbolic links to these files,
/// and ignores one that is missing or not a file. One that cannot be read is an error, where git
/// warns and goes on without it.
fn check_file(
    path: &Path,
    how: Use,
    uncertain: &dyn Fn(&[u8]) -> Option<String>,
) -> Result<(), Error> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if is_absent(&err) => return Ok(()),
        Err(err) => return Err(unreadable(&ATTRIBUTES, path, &err)),
    };
    if !metadata.is_file() {
        return Ok(());
    }
    let problem = match size_problem(metadata.len()) {
        Some(problem) => Some(problem.to_owned()),
        None => {
            let data = std::fs::read(path).map_err(|err| unreadable(&ATTRIBUTES, path, &err))?;
            // git and gix both remove a byte order mark from files.
            let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data);
            content_problem(data)
                .map(String::from)
                .or_else(|| match how {
                    Use::Applied => None,
                    Use::Uncertain => uncertain(data),
                })
        }
    };
    match problem {
        Some(problem) => Err(Error::Unsupported(format!(
            "the attribute file {} {problem}",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// The paths in the worktree at `workdir` that lead to the global attribute file of `repo`, which
/// [`apply()`] made, or to its `info/attributes`, which may be a symbolic link: the file itself,
/// and each directory and symbolic link on the way to it, relative to the worktree and passed
/// through `key`, which makes names equal that the filesystem takes for the same. Empty if the way
/// does not lead through the worktree.
pub(crate) fn paths_in_worktree(
    repo: &gix::Repository,
    workdir: &Path,
    key: impl Fn(&BStr) -> BString,
) -> Result<Vec<BString>, Error> {
    let info = repo.common_dir().join("info").join("attributes");
    let files = [
        locate(repo)?,
        std::path::absolute(info).map_err(Error::Worktree)?,
    ];
    let workdir = std::path::absolute(workdir).map_err(Error::Worktree)?;
    let key = |path: &Path| -> Result<BString, Error> {
        let path = gix::path::into_bstr(path).map_err(Error::boxed(Error::Attributes))?;
        Ok(key(gix::path::to_unix_separators_on_windows(path).as_bstr()))
    };
    let mut root = key(&steps(&workdir).1)?;
    if !root.ends_with(b"/") {
        root.push(b'/');
    }
    let mut paths = Vec::new();
    for step in files.iter().flat_map(|file| steps(file).0) {
        if let Some(path) = key(&step)?.strip_prefix(root.as_slice()) {
            paths.push(path.into());
        }
    }
    Ok(paths)
}

/// Every path looked up on the way to the absolute path `path`, following symbolic links, and
/// where it leads. What is below something missing is taken as it is.
fn steps(path: &Path) -> (Vec<PathBuf>, PathBuf) {
    // The components still to look up, the next one last.
    let mut pending: Vec<PathBuf> = Vec::new();
    let push = |pending: &mut Vec<PathBuf>, path: &Path| {
        let from = pending.len();
        pending.extend(
            path.components()
                .map(|part| PathBuf::from(part.as_os_str())),
        );
        pending[from..].reverse();
    };
    push(&mut pending, path);
    let (mut steps, mut reached, mut links) = (Vec::new(), PathBuf::new(), 0);
    while let Some(part) = pending.pop() {
        match part.components().next() {
            Some(Component::Prefix(prefix)) => {
                reached = match prefix.kind() {
                    Prefix::Disk(disk) | Prefix::VerbatimDisk(disk) => {
                        format!("{}:", char::from(disk.to_ascii_uppercase())).into()
                    }
                    _ => part,
                }
            }
            Some(Component::ParentDir) => {
                reached.pop();
            }
            Some(Component::Normal(_)) => {
                let step = reached.join(&part);
                match std::fs::read_link(&step) {
                    Ok(target) if links < MAX_LINKS => {
                        links += 1;
                        push(&mut pending, &target);
                    }
                    _ => reached.clone_from(&step),
                }
                steps.push(step);
            }
            Some(Component::RootDir) => reached.push(&part),
            Some(Component::CurDir) | None => {}
        }
    }
    (steps, reached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::sec::Permission;

    /// An environment with the variables `vars`, where `permissions` may be changed.
    fn with<T>(
        vars: &[(&str, &str)],
        windows: bool,
        change: impl FnOnce(&mut gix::open::permissions::Environment),
        f: impl FnOnce(&Environment<'_>) -> T,
    ) -> T {
        let mut permissions = gix::open::permissions::Environment::all();
        change(&mut permissions);
        f(&Environment {
            var: &|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.into())
            },
            is_dir: &|path| path == Path::new("H:/share"),
            windows,
            permissions,
        })
    }

    fn unchanged(_: &mut gix::open::permissions::Environment) {}

    fn default_file(vars: &[(&str, &str)], windows: bool) -> Option<PathBuf> {
        with(vars, windows, unchanged, |env| {
            env.default_file("attributes")
        })
    }

    #[test]
    fn attributes_that_change_a_merge_are_a_problem() {
        let has_problem =
            |text: &str| merge_problem(text.as_bytes(), &|driver| driver == "image").is_some();
        for text in [
            "* merge=union",
            "* -merge",
            "* conflict-marker-size=9",
            "* diff",
            "* -diff",
            "* diff=image",
        ] {
            assert!(has_problem(text), "{text}");
        }
        for text in ["* diff=cpp", "* whitespace=cr-at-eol", "# merge"] {
            assert!(!has_problem(text), "{text}");
        }
    }

    #[test]
    fn the_default_file_is_the_one_git_reads() {
        let file = |path: &str| Some(PathBuf::from(path));
        let home = ("HOME", "/home/x");
        assert_eq!(
            default_file(&[home, ("XDG_CONFIG_HOME", "/xdg")], false),
            file("/xdg/git/attributes")
        );
        assert_eq!(
            default_file(&[home, ("XDG_CONFIG_HOME", "")], false),
            file("/home/x/.config/git/attributes")
        );
        assert_eq!(
            default_file(&[("HOME", "")], false),
            file("/.config/git/attributes")
        );
        assert_eq!(default_file(&[("USERPROFILE", "/u")], false), None);
        assert_eq!(
            default_file(&[("XDG_CONFIG_HOME", "rel")], false),
            file("rel/git/attributes")
        );
        let share = [
            ("HOMEDRIVE", "H:"),
            ("HOMEPATH", "/share"),
            ("USERPROFILE", "/u"),
        ];
        assert_eq!(
            default_file(&share, true),
            file("H:/share/.config/git/attributes")
        );
        let gone = [
            ("HOMEDRIVE", "H:"),
            ("HOMEPATH", "/gone"),
            ("USERPROFILE", "/u"),
        ];
        assert_eq!(default_file(&gone, true), file("/u/.config/git/attributes"));
    }

    #[test]
    fn variables_the_options_leave_out_are_not_used() {
        let vars = [("HOME", "/home/x"), ("XDG_CONFIG_HOME", "/xdg")];
        let file = with(
            &vars,
            false,
            |env| env.xdg_config_home = Permission::Deny,
            |env| env.default_file("attributes"),
        );
        assert_eq!(file, None);
        let file = with(
            &vars[..1],
            false,
            |env| env.home = Permission::Deny,
            |env| env.default_file("attributes"),
        );
        assert_eq!(file, None);
        let no_system = with(
            &[("GIT_ATTR_NOSYSTEM", "bogus")],
            false,
            |env| env.git_prefix = Permission::Deny,
            |env| env.no_system(),
        );
        assert!(matches!(no_system, Ok(None)));
    }

    #[test]
    fn no_system_is_a_boolean() {
        let read = |value| {
            with(&[("GIT_ATTR_NOSYSTEM", value)], false, unchanged, |env| {
                env.no_system()
            })
        };
        for value in ["1", "true", "on"] {
            assert!(matches!(read(value), Ok(Some(true))), "{value}");
        }
        for value in ["", "0", "false"] {
            assert!(matches!(read(value), Ok(Some(false))), "{value}");
        }
        assert!(matches!(read("bogus"), Err(Error::Unsupported(_))));
    }

    #[test]
    fn the_last_value_of_the_setting_counts() {
        let base = std::path::absolute("/base").expect("absolute");
        let pick = |values: &[Option<&str>], use_default| {
            let values: Vec<_> = values.iter().map(|v| v.map(BString::from)).collect();
            with(&[("HOME", "/home/x")], false, unchanged, |env| {
                choose(&ATTRIBUTES, &values, &base, use_default, env)
            })
        };
        let picked = |values: &[Option<&str>]| pick(values, true).expect("a value git reads");
        let default = Some(base.join(Path::new("/home/x/.config/git/attributes")));
        assert_eq!(picked(&[]), default);
        assert_eq!(picked(&[Some("a"), Some("d/b")]), Some(base.join("d/b")));
        assert_eq!(picked(&[Some("a"), Some("")]), None);
        assert_eq!(picked(&[Some("a"), Some(":(optional)gone")]), default);
        assert_eq!(picked(&[Some(":(optional)")]), default);
        assert_eq!(
            picked(&[Some("~/a")]),
            Some(base.join(Path::new("/home/x/a")))
        );
        assert_eq!(
            picked(&[Some("~//a")]),
            Some(base.join(Path::new("/home/x/a")))
        );
        assert!(matches!(pick(&[], false), Ok(None)));
        for refused in [None, Some("%(prefix)/etc/a"), Some("~no-such-user-here/a")] {
            assert!(
                matches!(
                    pick(&[refused, Some("a")], true),
                    Err(Error::Unsupported(_))
                ),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn system_files_are_applied_only_where_git_reads_the_same() {
        let path = |path: &str| PathBuf::from(path);
        let windows = Some(path("C:/Git/etc/gitattributes"));
        let read = || windows.iter().cloned().collect::<Vec<_>>();
        let files = |allowed, no_system, read| {
            system_files(true, allowed, no_system, windows.clone(), read)
        };
        let file = path("C:/Git/etc/gitattributes");
        assert_eq!(files(true, None, read()), [(file.clone(), Use::Applied)]);
        assert_eq!(
            files(true, Some(false), vec![]),
            [(file.clone(), Use::Uncertain)]
        );
        assert_eq!(files(true, Some(true), vec![]), []);
        // With `git_binary`, gix reads the file whatever the variable says.
        assert_eq!(files(true, Some(true), read()), [(file, Use::Uncertain)]);

        let unix = |allowed, no_system, read| system_files(false, allowed, no_system, None, read);
        let all: Vec<_> = SYSTEM_FILES
            .iter()
            .map(|file| (path(file), Use::Uncertain))
            .collect();
        assert_eq!(unix(true, None, vec![path(SYSTEM_FILES[0])]), all);
        assert_eq!(unix(true, Some(false), vec![]), all);
        assert_eq!(unix(true, Some(true), vec![]), []);
        assert_eq!(unix(false, None, vec![]), []);
    }

    #[cfg(unix)]
    #[test]
    fn every_link_on_the_way_is_a_step() {
        let dir =
            std::env::temp_dir().join(format!("gitperoxide-attributes-{}", std::process::id()));
        // Left by a failed run of a process with the same id.
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir(&dir).expect("create temporary directory");
        let root = std::fs::canonicalize(&dir).expect("canonicalize");
        let work = root.join("work");
        std::fs::create_dir_all(work.join("d")).expect("create directory");
        let link = |to: &str, at: PathBuf| std::os::unix::fs::symlink(to, at).expect("link");
        link("work", root.join("other"));
        link("e", work.join("c"));
        link("d", work.join("e"));
        link("../f", work.join("d/attrs"));
        let (steps, reached) = steps(&root.join("other/c/attrs"));
        assert_eq!(reached, work.join("f"));
        for step in ["c", "e", "d", "d/attrs", "f"] {
            assert!(steps.contains(&work.join(step)), "{step}: {steps:?}");
        }
        // A link to itself ends.
        link("loop", root.join("loop"));
        super::steps(&root.join("loop/x"));
        std::fs::remove_dir_all(&root).expect("remove temporary directory");
    }
}
