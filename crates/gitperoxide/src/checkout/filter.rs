//! Filter drivers: the programs that `filter.<driver>.*` configures, run as git runs them when
//! the caller allows it ([`Prepare::run_filters()`](super::Prepare::run_filters)).
//!
//! The drivers are started and spoken to here rather than through gix-filter, which offers no
//! way to stop a driver from outside: a Git LFS server that does not answer keeps a checkout
//! waiting for minutes, and the caller must be able to interrupt it. Every wait for a driver
//! checks `should_interrupt`; the input and output of a driver are handled by threads of their
//! own, which the caller does not wait for once it gives up.
//!
//! A driver is read from the configuration, never from the repository's content, as git reads
//! it. Single-file drivers (`smudge`, `clean`) run once per file through the shell, with `%f`
//! replaced by the quoted path; a `process` runs once for the whole checkout and speaks the
//! long-running filter protocol of `gitattributes(5)`, including delayed output.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use gix::bstr::{BStr, BString, ByteSlice};

use super::{Error, FilterError};

/// How often a wait for a driver checks `should_interrupt`.
const POLL: Duration = Duration::from_millis(100);

/// The most data a pkt-line carries (`LARGE_PACKET_DATA_MAX` in git).
const MAX_PACKET_DATA: usize = 65516;

/// Variables of the environment that name parts of a repository or its configuration, which a
/// driver must not inherit: the driver's own `git` would look at another repository, or read
/// other settings, than the checkout. git clears most of them for commands it runs in another
/// repository (`local_repo_env`); `GIT_CONFIG_PARAMETERS` holds `git -c` settings, which
/// gitperoxide does not read.
const INHERITED_VARIABLES: &[&str] = &[
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INTERNAL_SUPER_PREFIX",
];

/// A filter driver as the configuration defines it.
#[derive(Debug, Clone)]
pub(crate) struct Driver {
    /// The name the `filter` attribute gives.
    pub name: BString,
    commands: Commands,
    /// `filter.<driver>.required`: a failure fails the checkout instead of leaving the file
    /// unconverted.
    pub required: bool,
}

#[derive(Debug, Clone)]
enum Commands {
    /// A non-empty `filter.<driver>.process`.
    Process(BString),
    /// Without `process`, the non-empty `smudge` and `clean` commands.
    Single {
        smudge: Option<BString>,
        clean: Option<BString>,
    },
    /// An empty `process`, with which git runs neither `process` nor `smudge` and `clean`.
    Nothing,
}

/// What a driver converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    /// From the index to the worktree.
    Smudge,
    /// From the worktree to the index.
    Clean,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Operation::Smudge => "smudge",
            Operation::Clean => "clean",
        }
    }
}

/// The command a driver runs for an operation.
enum Command<'a> {
    Process(&'a BStr),
    Single(&'a BStr),
}

impl Driver {
    /// Read the driver `name` from `config`, as git reads it: the last value of each key counts,
    /// in all sections `[filter "<name>"]` with that exact name.
    ///
    /// Settings that git fails on, or that gitperoxide reads in another way than git, are refused
    /// with [`Error::Unsupported`]: `process`, `smudge` or `clean` without a value, and a
    /// `required` that is neither a boolean word nor a decimal number.
    pub(crate) fn read(config: &gix::config::Snapshot<'_>, name: &BStr) -> Result<Driver, Error> {
        const KEYS: [&str; 4] = ["process", "smudge", "clean", "required"];
        let mut values: [Option<Option<BString>>; 4] = Default::default();
        let sections = config
            .plumbing()
            .sections_by_name("filter")
            .into_iter()
            .flatten()
            .filter(|section| section.header().subsection_name() == Some(name));
        for section in sections {
            for (value, key) in values.iter_mut().zip(KEYS) {
                if let Some(found) = section.body().value_implicit(key) {
                    *value = Some(found);
                }
            }
        }
        let [process, smudge, clean, required] = values;
        let command = |value: Option<Option<BString>>, key: &str| match value {
            Some(None) => Err(Error::Unsupported(format!(
                "filter.{name}.{key} without a value, on which git fails"
            ))),
            Some(Some(value)) => Ok(Some(value)),
            None => Ok(None),
        };
        let process = command(process, "process")?;
        let smudge = command(smudge, "smudge")?.filter(|value| !value.is_empty());
        let clean = command(clean, "clean")?.filter(|value| !value.is_empty());
        let commands = match process {
            Some(process) if process.is_empty() => Commands::Nothing,
            Some(process) => Commands::Process(process),
            None => Commands::Single { smudge, clean },
        };
        let required = match required {
            None => false,
            Some(None) => true,
            Some(Some(value)) => parse_boolean(value.as_bstr()).ok_or_else(|| {
                Error::Unsupported(format!(
                    "filter.{name}.required={value}, which gitperoxide does not read as git does"
                ))
            })?,
        };
        Ok(Driver {
            name: name.to_owned(),
            commands,
            required,
        })
    }

    fn command(&self, operation: Operation) -> Option<Command<'_>> {
        match &self.commands {
            Commands::Process(process) => Some(Command::Process(process.as_bstr())),
            Commands::Single { smudge, clean } => match operation {
                Operation::Smudge => smudge.as_ref(),
                Operation::Clean => clean.as_ref(),
            }
            .map(|command| Command::Single(command.as_bstr())),
            Commands::Nothing => None,
        }
    }
}

/// A boolean as git reads it: `true`, `yes`, `on`, `false`, `no`, `off` and the empty value in
/// any case, or a decimal number, which is true unless it is zero. git also reads numbers in other
/// bases and with unit suffixes, which are refused here.
fn parse_boolean(value: &BStr) -> Option<bool> {
    let lower = value.to_ascii_lowercase();
    match lower.as_slice() {
        b"true" | b"yes" | b"on" => Some(true),
        b"false" | b"no" | b"off" | b"" => Some(false),
        _ => {
            let digits = lower.strip_prefix(b"-").unwrap_or(&lower);
            let digits = digits.strip_prefix(b"+").unwrap_or(digits);
            (!digits.is_empty() && digits.iter().all(u8::is_ascii_digit))
                .then(|| digits.iter().any(|&digit| digit != b'0'))
        }
    }
}

/// Replace `%f` in the command `template` with the path, quoted for the shell, and `%%` with `%`,
/// as git does. Any other `%` stays.
fn expand(template: &BStr, path: &BStr) -> BString {
    let mut command = BString::default();
    let mut rest = template.as_bytes();
    while let Some(at) = rest.find_byte(b'%') {
        command.extend_from_slice(&rest[..at]);
        rest = &rest[at + 1..];
        match rest.first() {
            Some(b'%') => {
                command.push(b'%');
                rest = &rest[1..];
            }
            Some(b'f') => {
                quote(path, &mut command);
                rest = &rest[1..];
            }
            _ => command.push(b'%'),
        }
    }
    command.extend_from_slice(rest);
    command
}

/// Quote `value` for the shell in single quotes, as git's `sq_quote_buf`: `'` and `!` are put
/// outside the quotes with a backslash.
fn quote(value: &BStr, out: &mut BString) {
    out.push(b'\'');
    for &byte in value.as_bytes() {
        if byte == b'\'' || byte == b'!' {
            out.extend_from_slice(b"'\\");
            out.push(byte);
            out.push(b'\'');
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
}

/// How drivers are started: in the root of the worktree, with the variables that describe the
/// repository, as git starts them.
pub(crate) struct Launch {
    context: gix::command::Context,
    workdir: PathBuf,
    removed: Vec<&'static str>,
    index_file: Option<PathBuf>,
}

impl Launch {
    pub(crate) fn new(repo: &gix::Repository) -> Result<Launch, Error> {
        let context = repo
            .command_context()
            .map_err(Error::boxed(Error::Attributes))?;
        let workdir = context.worktree_dir.clone().ok_or(Error::NoWorktree)?;
        let mut removed = INHERITED_VARIABLES.to_vec();
        // The settings of `GIT_CONFIG_COUNT` reach the driver's `git` only where gitperoxide
        // read them too.
        if !repo.open_options().permissions.config.env {
            removed.push("GIT_CONFIG_COUNT");
        }
        // An index of another place, as `GIT_INDEX_FILE` names it to gix, is the one checked
        // out; the driver's `git` reads `.lfsconfig` from it.
        let default_index = repo.git_dir().join("index");
        let index_file = (repo.index_path() != default_index)
            .then(|| repo.current_dir().join(repo.index_path()));
        Ok(Launch {
            context,
            workdir,
            removed,
            index_file,
        })
    }

    fn spawn(&self, command: &BStr) -> std::io::Result<Child> {
        let program: OsString = gix::path::from_bstr(command)
            .map_err(std::io::Error::other)?
            .into_owned()
            .into();
        // A command without shell syntax is started without a shell, as git for Windows does:
        // the shell would split it the same way, and the process an interrupt kills is then the
        // driver itself. Debian's `sh` keeps running as the parent of the program it starts.
        let mut command: std::process::Command = gix::command::prepare(program)
            .command_may_be_shell_script_allow_manual_argument_splitting()
            .with_context(self.context.clone())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .try_into()
            .map_err(std::io::Error::other)?;
        // Variables that the context or the command line set stay.
        let set: HashSet<OsString> = command
            .get_envs()
            .map(|(name, _)| name.to_owned())
            .collect();
        for name in &self.removed {
            if !set.contains(std::ffi::OsStr::new(name)) {
                command.env_remove(name);
            }
        }
        if let Some(index_file) = &self.index_file {
            command.env("GIT_INDEX_FILE", index_file);
        }
        command.current_dir(&self.workdir);
        command.spawn()
    }
}

/// A started driver, killed and reaped when dropped unless it exited.
struct Running {
    child: Child,
    exited: bool,
}

impl Running {
    /// Wait for the driver to exit, checking `should_interrupt`.
    fn wait(
        &mut self,
        should_interrupt: &AtomicBool,
    ) -> Result<std::io::Result<ExitStatus>, Error> {
        let mut pause = Duration::from_millis(1);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exited = true;
                    return Ok(Ok(status));
                }
                Ok(None) => {}
                Err(err) => return Ok(Err(err)),
            }
            if should_interrupt.load(Ordering::Relaxed) {
                return Err(Error::Interrupted);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(POLL);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.exited {
            // Only the driver itself is stopped; programs it started may go on.
            self.child.kill().ok();
            // Reaped, so that no zombie is left in a long-running application.
            self.child.wait().ok();
        }
    }
}

/// Receive from `events`, checking `should_interrupt` while waiting. `None` if the sender is
/// gone.
fn receive<T>(events: &Receiver<T>, should_interrupt: &AtomicBool) -> Result<Option<T>, Error> {
    loop {
        if should_interrupt.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        match events.recv_timeout(POLL) {
            Ok(event) => return Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// What a driver gets as its input.
#[derive(Clone)]
pub(crate) enum Input {
    /// The bytes, such as a blob converted for the worktree.
    Bytes(Arc<[u8]>),
    /// The content of a file, such as one of the worktree.
    File(PathBuf),
}

impl Input {
    fn write_to(
        &self,
        out: &mut dyn Write,
        mut each: impl FnMut(&mut dyn Write, &[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        match self {
            Input::Bytes(bytes) => {
                for chunk in bytes.chunks(MAX_PACKET_DATA) {
                    each(out, chunk)?;
                }
                Ok(())
            }
            Input::File(path) => {
                let mut file = std::fs::File::open(path)?;
                let mut buf = vec![0; MAX_PACKET_DATA];
                loop {
                    let read = match file.read(&mut buf) {
                        Ok(0) => return Ok(()),
                        Ok(read) => read,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    };
                    each(out, &buf[..read])?;
                }
            }
        }
    }
}

/// What [`Runner::fetch_delayed`] works on.
struct Round<'a, 'job> {
    command: &'a BStr,
    /// Which start of the process delayed the files.
    started: u64,
    jobs: &'a [Job<'job>],
    results: &'a mut [Option<Smudged>],
}

/// What became of the conversion of one file.
#[derive(Debug)]
pub(crate) enum Converted {
    /// The driver converted it.
    Done,
    /// No command of the driver applies, or the process does not offer the operation.
    NotRun,
    /// The driver failed.
    Failed(FilterError),
}

/// A file to convert for the worktree.
pub(crate) struct Job<'a> {
    pub path: &'a BStr,
    pub blob: gix::ObjectId,
    pub driver: &'a Driver,
    /// Where the driver's output goes.
    pub output: PathBuf,
}

/// Loads the input of the job with the given index: the blob with `ident` and end-of-line
/// conversion applied, which the driver gets. Inputs are loaded one at a time, not kept.
pub(crate) type LoadInput<'a> = dyn FnMut(usize) -> Result<Arc<[u8]>, Error> + 'a;

/// What [`Runner::smudge_all()`] made of a job.
#[derive(Debug)]
pub(crate) enum Smudged {
    /// The output has what the driver wrote.
    Converted,
    /// The output has the input. The failure is reported to the caller where it was one.
    Unconverted(Option<FilterError>),
}

/// The value of `ref` and `treeish` that a process gets with each file, as git sends them.
#[derive(Debug, Default, Clone)]
pub(crate) struct Metadata {
    pub ref_name: Option<BString>,
    pub treeish: Option<gix::ObjectId>,
}

/// What [`Runner::clean`] did with a file.
pub(crate) enum Cleaned {
    /// The driver converted it.
    Converted,
    /// The driver has no command for it.
    NotRun,
    /// The driver, which is not required, failed.
    Failed(FilterError),
}

/// Runs the drivers of one checkout.
pub(crate) struct Runner<'a> {
    launch: Launch,
    metadata: Metadata,
    processes: HashMap<BString, Process>,
    /// Per `process` command, the operations it answered with `abort`: they are not asked for
    /// again, and fail.
    aborted: HashMap<BString, HashSet<&'static str>>,
    /// How many processes were started, to tell a process from one started in its place.
    starts: u64,
    should_interrupt: &'a AtomicBool,
}

impl<'a> Runner<'a> {
    pub(crate) fn new(
        launch: Launch,
        metadata: Metadata,
        should_interrupt: &'a AtomicBool,
    ) -> Self {
        Runner {
            launch,
            metadata,
            processes: HashMap::new(),
            aborted: HashMap::new(),
            starts: 0,
            should_interrupt,
        }
    }

    /// Run the clean side of `driver` on the worktree file `file` at `path`, into `output`, as
    /// git runs it to compare a file with its blob: a `process` gets only the path, without
    /// `ref`, `treeish` or `blob`. A required driver that did not convert fails with
    /// [`Error::Filter`].
    pub(crate) fn clean(
        &mut self,
        driver: &Driver,
        path: &BStr,
        file: &Path,
        output: &Path,
    ) -> Result<Cleaned, Error> {
        let input = || Input::File(file.to_owned());
        let converted = match driver.command(Operation::Clean) {
            None => Converted::NotRun,
            Some(Command::Single(command)) => {
                let mut sink = create(output, path)?;
                self.run_single(command, path, input(), &mut |data| {
                    write_output(&mut sink, data, path)
                })?
            }
            Some(Command::Process(command)) => {
                let command = command.to_owned();
                let request = Request::Filter {
                    command: Operation::Clean.name(),
                    headers: vec![line("pathname=", path)],
                    content: Some(input()),
                    can_delay: false,
                };
                match self.request(command.as_bstr(), Operation::Clean, path, request, output)? {
                    Reply::Converted(converted) => converted,
                    Reply::Delayed => unreachable!("delay is not offered to clean"),
                }
            }
        };
        let (failure, unconverted) = match converted {
            Converted::Done => return Ok(Cleaned::Converted),
            Converted::NotRun => (FilterError::NotRun, true),
            Converted::Failed(failure) => (failure, false),
        };
        if driver.required {
            return Err(Error::Filter {
                path: path.to_owned(),
                driver: driver.name.clone(),
                source: failure,
            });
        }
        Ok(if unconverted {
            Cleaned::NotRun
        } else {
            Cleaned::Failed(failure)
        })
    }

    /// Convert each job's input for the worktree into its output, in order, with delayed output
    /// fetched at the end. A failure of a required driver stops with [`Error::Filter`] at once.
    /// Otherwise each job gets a result, and the output of a job that was not converted holds the
    /// input. `progress` counts the files.
    pub(crate) fn smudge_all(
        &mut self,
        jobs: &[Job<'_>],
        load: &mut LoadInput<'_>,
        progress: &mut dyn gix::Count,
    ) -> Result<Vec<Smudged>, Error> {
        let mut results: Vec<Option<Smudged>> = (0..jobs.len()).map(|_| None).collect();
        // Per process, the delayed paths and their jobs.
        // Per process, which start of it delayed them: a process started again has not
        // received what the one before delayed.
        let mut delayed: Vec<((BString, u64), HashMap<BString, usize>)> = Vec::new();
        for (index, job) in jobs.iter().enumerate() {
            let converted = match job.driver.command(Operation::Smudge) {
                None => Converted::NotRun,
                Some(Command::Single(command)) => {
                    let input = load(index)?;
                    let mut output = create(&job.output, job.path)?;
                    self.run_single(command, job.path, Input::Bytes(input), &mut |data| {
                        write_output(&mut output, data, job.path)
                    })?
                }
                Some(Command::Process(command)) => {
                    let command = command.to_owned();
                    let request = self.smudge_request(job, Some(load(index)?));
                    match self.request(
                        command.as_bstr(),
                        Operation::Smudge,
                        job.path,
                        request,
                        &job.output,
                    )? {
                        Reply::Delayed => {
                            let started = self.processes[&command].started;
                            let key = (command.clone(), started);
                            match delayed.iter_mut().find(|(delayed, _)| *delayed == key) {
                                Some((_, paths)) => paths,
                                None => {
                                    delayed.push((key, HashMap::new()));
                                    &mut delayed.last_mut().expect("just pushed").1
                                }
                            }
                            .insert(job.path.to_owned(), index);
                            continue;
                        }
                        Reply::Converted(converted) => converted,
                    }
                }
            };
            results[index] = Some(self.settle(index, job, converted, load)?);
            progress.inc();
        }

        // As git does, each round asks every process that delayed files for one list, in the
        // order of their commands, until each has answered with an empty list.
        delayed.sort_by(|a, b| a.0.cmp(&b.0));
        let mut asking: Vec<bool> = vec![true; delayed.len()];
        while asking.contains(&true) {
            for (asked, ((command, started), waiting)) in asking.iter_mut().zip(&mut delayed) {
                if *asked {
                    let round = Round {
                        command: command.as_bstr(),
                        started: *started,
                        jobs,
                        results: &mut results,
                    };
                    *asked = self.fetch_delayed(round, waiting, load, progress)?;
                }
            }
        }
        for (_, waiting) in delayed {
            // What the process never returned failed.
            let mut left: Vec<usize> = waiting.into_values().collect();
            left.sort_unstable();
            for index in left {
                let failure = FilterError::Protocol(
                    "the process delayed the file and did not return it".into(),
                );
                let converted = Converted::Failed(failure);
                results[index] = Some(self.settle(index, &jobs[index], converted, load)?);
                progress.inc();
            }
        }
        Ok(results
            .into_iter()
            .map(|result| result.expect("every job has a result"))
            .collect())
    }

    /// Ask the process of `round` for one list of the delayed files it has ready, and fetch
    /// them in the order of their paths, as git sorts the list. Return whether to ask it again:
    /// not once it answered with an empty list, failed, or named a file it did not delay, as
    /// git does not.
    fn fetch_delayed(
        &mut self,
        round: Round<'_, '_>,
        waiting: &mut HashMap<BString, usize>,
        load: &mut LoadInput<'_>,
        progress: &mut dyn gix::Count,
    ) -> Result<bool, Error> {
        let Round {
            command,
            started,
            jobs,
            results,
        } = round;
        // A process that stopped meanwhile has lost what it delayed, also where another one was
        // started in its place.
        let same = |runner: &Self| {
            runner
                .processes
                .get(command)
                .is_some_and(|process| process.started == started)
        };
        if !same(self) {
            return Ok(false);
        }
        let process = self.processes.remove(command).expect("just found");
        if process.send(Request::List).is_err() {
            return Ok(false);
        }
        let (mut paths, status) = match receive(&process.events, self.should_interrupt)? {
            Some(Event::Listed(paths, status)) => (paths, status),
            _ => return Ok(false),
        };
        match status.as_slice() {
            b"success" => {}
            b"error" => {
                self.processes.insert(command.to_owned(), process);
                return Ok(false);
            }
            // `abort` too, which cannot tell which operation it gives up.
            _ => return Ok(false),
        }
        self.processes.insert(command.to_owned(), process);
        paths.sort();
        paths.dedup();
        let mut ask_again = !paths.is_empty();
        for path in paths {
            let index = match waiting.remove(&path) {
                Some(index) => index,
                // Not delayed, or returned before. The other files of the list are still fetched.
                None => {
                    ask_again = false;
                    continue;
                }
            };
            let job = &jobs[index];
            // Only the process that delayed the file has its content: one started again in its
            // place would convert the empty content that fetching sends.
            let converted = if same(self) {
                let request = self.smudge_request(job, None);
                match self.request(command, Operation::Smudge, job.path, request, &job.output)? {
                    Reply::Converted(converted) => converted,
                    Reply::Delayed => unreachable!("delay is not offered when fetching"),
                }
            } else {
                Converted::Failed(FilterError::Protocol(
                    "the process stopped before it returned the file".into(),
                ))
            };
            results[index] = Some(self.settle(index, job, converted, load)?);
            progress.inc();
        }
        Ok(ask_again && same(self))
    }

    /// The request to smudge `job`: with its `input` the first time, which may be delayed, and
    /// without when fetching it after a delay.
    fn smudge_request(&self, job: &Job<'_>, input: Option<Arc<[u8]>>) -> Request {
        let mut headers = vec![line("pathname=", job.path)];
        if let Some(ref_name) = &self.metadata.ref_name {
            headers.push(line("ref=", ref_name.as_bstr()));
        }
        if let Some(treeish) = &self.metadata.treeish {
            headers.push(line(
                "treeish=",
                treeish.to_hex().to_string().as_str().into(),
            ));
        }
        headers.push(line("blob=", job.blob.to_hex().to_string().as_str().into()));
        Request::Filter {
            command: Operation::Smudge.name(),
            headers,
            can_delay: input.is_some(),
            content: input.map(Input::Bytes),
        }
    }

    /// Turn `converted` into the result of `job`, writing the input to the output where the
    /// driver did not convert it, or fail if the driver is required.
    fn settle(
        &self,
        index: usize,
        job: &Job<'_>,
        converted: Converted,
        load: &mut LoadInput<'_>,
    ) -> Result<Smudged, Error> {
        let failure = match converted {
            Converted::Done => return Ok(Smudged::Converted),
            Converted::NotRun => None,
            Converted::Failed(failure) => Some(failure),
        };
        if job.driver.required {
            return Err(Error::Filter {
                path: job.path.to_owned(),
                driver: job.driver.name.clone(),
                source: failure.unwrap_or(FilterError::NotRun),
            });
        }
        let input = load(index)?;
        let mut output = create(&job.output, job.path)?;
        write_output(&mut output, &input, job.path)?;
        Ok(Smudged::Unconverted(failure))
    }

    /// Run the single-file `command` for `path` on `input`, passing its output to `sink`.
    fn run_single(
        &self,
        command: &BStr,
        path: &BStr,
        input: Input,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Converted, Error> {
        let command = expand(command, path);
        let mut child = match self.launch.spawn(command.as_bstr()) {
            Ok(child) => Running {
                child,
                exited: false,
            },
            Err(err) => return Ok(Converted::Failed(FilterError::Start(err))),
        };
        let stdin = child.child.stdin.take().expect("piped");
        let stdout = child.child.stdout.take().expect("piped");

        // The input is written by a thread of its own, as a driver may write output before it
        // read all its input.
        let (written_tx, written) = sync_channel(1);
        std::thread::spawn(move || {
            let mut stdin = BufWriter::new(stdin);
            let result = input
                .write_to(&mut stdin, |out, data| out.write_all(data))
                .and_then(|()| stdin.flush());
            // A driver may stop reading before the end, as git accepts.
            let result = match result {
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                result => result,
            };
            written_tx.send(result).ok();
        });
        let (chunks_tx, chunks) = sync_channel(4);
        std::thread::spawn(move || read_chunks(stdout, &chunks_tx));

        loop {
            match receive(&chunks, self.should_interrupt)? {
                Some(Ok(chunk)) if chunk.is_empty() => break,
                Some(Ok(chunk)) => sink(&chunk)?,
                Some(Err(err)) => return Ok(Converted::Failed(FilterError::Io(err))),
                None => {
                    return Ok(Converted::Failed(FilterError::Io(std::io::Error::other(
                        "reading the output stopped",
                    ))));
                }
            }
        }
        let written = receive(&written, self.should_interrupt)?;
        let status = child.wait(self.should_interrupt)?;
        match (written, status) {
            (Some(Err(err)), _) | (_, Err(err)) => Ok(Converted::Failed(FilterError::Io(err))),
            (None, _) => Ok(Converted::Failed(FilterError::Io(std::io::Error::other(
                "writing the input stopped",
            )))),
            (_, Ok(status)) if !status.success() => {
                Ok(Converted::Failed(FilterError::Exit(status)))
            }
            _ => Ok(Converted::Done),
        }
    }

    /// Send `request` about `path` to the process `command`, starting it if needed, and write
    /// the output to `output`.
    ///
    /// The process is taken out of [`Runner::processes`] while it answers, and put back unless it
    /// broke the protocol or exited: the next file then starts it again, as git does. If the
    /// wait is interrupted, it is dropped, which stops it.
    fn request(
        &mut self,
        command: &BStr,
        operation: Operation,
        path: &BStr,
        mut request: Request,
        output: &Path,
    ) -> Result<Reply, Error> {
        let failed = |failure| Ok(Reply::Converted(Converted::Failed(failure)));
        if self
            .aborted
            .get(command)
            .is_some_and(|aborted| aborted.contains(operation.name()))
        {
            return failed(FilterError::Status("abort".into()));
        }
        if b"pathname=".len() + path.len() + 1 > MAX_PACKET_DATA {
            return failed(FilterError::Protocol(
                "the path is too long for the process".into(),
            ));
        }
        let process = match self.processes.remove(command) {
            Some(process) => process,
            None => match Process::start(&self.launch, command, self.should_interrupt)? {
                Ok(mut process) => {
                    self.starts += 1;
                    process.started = self.starts;
                    process
                }
                Err(failure) => return failed(failure),
            },
        };
        if !process.capabilities.contains(operation.name()) {
            self.processes.insert(command.to_owned(), process);
            return Ok(Reply::Converted(Converted::NotRun));
        }
        if let Request::Filter { can_delay, .. } = &mut request {
            *can_delay &= process.capabilities.contains("delay");
        }
        let can_delay = matches!(
            request,
            Request::Filter {
                can_delay: true,
                ..
            }
        );
        if process.send(request).is_err() {
            return failed(FilterError::Protocol("the process exited".into()));
        }

        let mut file: Option<std::fs::File> = None;
        let status = loop {
            match receive(&process.events, self.should_interrupt)? {
                Some(Event::Chunk(data)) => {
                    let file = match &mut file {
                        Some(file) => file,
                        None => file.insert(create(output, path)?),
                    };
                    write_output(file, &data, path)?;
                }
                Some(Event::End(status)) => {
                    if file.is_none() {
                        create(output, path)?;
                    }
                    break status;
                }
                Some(Event::Answer(status)) if status == "delayed" && can_delay => {
                    self.processes.insert(command.to_owned(), process);
                    return Ok(Reply::Delayed);
                }
                Some(Event::Answer(status)) => break status,
                Some(Event::Broken(failure)) => return failed(failure),
                Some(Event::Ready(_) | Event::Listed(..)) | None => {
                    return failed(FilterError::Protocol("the process exited".into()));
                }
            }
        };
        let converted = match status.as_slice() {
            b"success" => Converted::Done,
            b"error" => Converted::Failed(FilterError::Status(status)),
            b"abort" => {
                self.aborted
                    .entry(command.to_owned())
                    .or_default()
                    .insert(operation.name());
                Converted::Failed(FilterError::Status(status))
            }
            // Anything else breaks the protocol: the process is not put back.
            _ => {
                return failed(FilterError::Protocol(format!(
                    "the process answered with the status '{status}'"
                )));
            }
        };
        self.processes.insert(command.to_owned(), process);
        Ok(Reply::Converted(converted))
    }

    /// Close the input and output of every process and wait for it to exit, as git does at the
    /// end of a checkout. The exit status is not looked at.
    pub(crate) fn finish(mut self) -> Result<(), Error> {
        for (_, mut process) in self.processes.drain() {
            // The thread closes the input and the output once the requests end.
            process.requests = None;
            process.running.wait(self.should_interrupt)?.ok();
        }
        Ok(())
    }
}

/// The answer of a process to a request about a file.
enum Reply {
    Converted(Converted),
    Delayed,
}

fn line(name: &str, value: &BStr) -> BString {
    let mut line = BString::from(name);
    line.extend_from_slice(value);
    line
}

/// Create or truncate the temporary file `file` for the converted content of `path`.
fn create(file: &Path, path: &BStr) -> Result<std::fs::File, Error> {
    std::fs::File::create(file).map_err(|err| temporary(err, path))
}

fn write_output(file: &mut std::fs::File, data: &[u8], path: &BStr) -> Result<(), Error> {
    file.write_all(data).map_err(|err| temporary(err, path))
}

fn temporary(err: std::io::Error, path: &BStr) -> Error {
    Error::Worktree(std::io::Error::new(
        err.kind(),
        format!("could not write the converted content of '{path}' to a temporary file: {err}"),
    ))
}

/// Read `stdout` and send its chunks, then an empty chunk at the end.
fn read_chunks(mut stdout: ChildStdout, chunks: &SyncSender<std::io::Result<Vec<u8>>>) {
    let mut buf = vec![0; 64 * 1024];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => {
                chunks.send(Ok(Vec::new())).ok();
                return;
            }
            Ok(read) => {
                if chunks.send(Ok(buf[..read].to_vec())).is_err() {
                    return;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                chunks.send(Err(err)).ok();
                return;
            }
        }
    }
}

/// A request to a process.
enum Request {
    /// Convert a file. `content` is `None` when fetching a delayed file, which is sent empty.
    Filter {
        command: &'static str,
        /// `pathname=`, `ref=`, `treeish=` and `blob=` lines, in this order, without the newline.
        headers: Vec<BString>,
        content: Option<Input>,
        can_delay: bool,
    },
    /// Ask for the delayed files that are ready.
    List,
}

/// What the thread of a process reports.
enum Event {
    /// The process introduced itself, with the capabilities it offers.
    Ready(HashSet<&'static str>),
    /// The status before the content, other than `success`.
    Answer(BString),
    /// Content.
    Chunk(Vec<u8>),
    /// The end of the content, with the status that counts.
    End(BString),
    /// The answer to [`Request::List`]: the paths and the status.
    Listed(Vec<BString>, BString),
    /// The process broke the protocol or could not be read from or written to; the thread
    /// stopped.
    Broken(FilterError),
}

/// A running filter process and the thread that speaks to it.
struct Process {
    running: Running,
    /// Dropping it ends the thread, which closes the input and the output.
    requests: Option<SyncSender<Request>>,
    events: Receiver<Event>,
    capabilities: HashSet<&'static str>,
    /// Which start of a process of its command it is, counted by the [`Runner`].
    started: u64,
}

impl Process {
    fn start(
        launch: &Launch,
        command: &BStr,
        should_interrupt: &AtomicBool,
    ) -> Result<Result<Process, FilterError>, Error> {
        let mut running = match launch.spawn(command) {
            Ok(child) => Running {
                child,
                exited: false,
            },
            Err(err) => return Ok(Err(FilterError::Start(err))),
        };
        let input = running.child.stdin.take().expect("piped");
        let output = running.child.stdout.take().expect("piped");
        let (requests, requests_rx) = sync_channel(0);
        // Bounded, so that content is passed on as it is written, without piling up in memory.
        let (events_tx, events) = sync_channel(4);
        std::thread::spawn(move || speak(input, output, &requests_rx, &events_tx));
        let capabilities = match receive(&events, should_interrupt)? {
            Some(Event::Ready(capabilities)) => capabilities,
            Some(Event::Broken(failure)) => return Ok(Err(failure)),
            _ => {
                return Ok(Err(FilterError::Protocol(
                    "the process exited during the handshake".into(),
                )));
            }
        };
        Ok(Ok(Process {
            running,
            requests: Some(requests),
            events,
            capabilities,
            started: 0,
        }))
    }

    fn send(&self, request: Request) -> Result<(), ()> {
        self.requests
            .as_ref()
            .ok_or(())?
            .send(request)
            .map_err(|_| ())
    }
}

/// Why the thread of a process stops.
enum Stop {
    /// Nobody listens any more.
    Gone,
    Broken(FilterError),
}

impl From<std::io::Error> for Stop {
    fn from(err: std::io::Error) -> Self {
        Stop::Broken(FilterError::Io(err))
    }
}

fn violation(what: impl Into<String>) -> Stop {
    Stop::Broken(FilterError::Protocol(what.into()))
}

/// Speak to a process: the handshake, then each request in turn.
fn speak(
    input: ChildStdin,
    output: ChildStdout,
    requests: &Receiver<Request>,
    events: &SyncSender<Event>,
) {
    let mut input = BufWriter::new(input);
    let mut output = BufReader::new(output);
    let send = |event: Event| events.send(event).map_err(|_| Stop::Gone);
    let result = (|| -> Result<(), Stop> {
        let capabilities = handshake(&mut input, &mut output)?;
        send(Event::Ready(capabilities))?;
        for request in requests {
            match request {
                Request::Filter {
                    command,
                    headers,
                    content,
                    can_delay,
                } => {
                    write_text(&mut input, format!("command={command}").as_bytes())?;
                    for header in &headers {
                        write_text(&mut input, header)?;
                    }
                    if can_delay {
                        write_text(&mut input, b"can-delay=1")?;
                    }
                    write_flush(&mut input)?;
                    if let Some(content) = &content {
                        content.write_to(&mut input, |out, data| write_packet(out, data))?;
                    }
                    write_flush(&mut input)?;
                    input.flush()?;

                    let status = read_status(&mut output)?
                        .ok_or_else(|| violation("the process answered without a status"))?;
                    if status != "success" {
                        send(Event::Answer(status))?;
                        continue;
                    }
                    while let Some(data) = read_packet(&mut output)? {
                        send(Event::Chunk(data))?;
                    }
                    // An empty list after the content keeps the status before it.
                    let status = read_status(&mut output)?.unwrap_or(status);
                    send(Event::End(status))?;
                }
                Request::List => {
                    write_text(&mut input, b"command=list_available_blobs")?;
                    write_flush(&mut input)?;
                    input.flush()?;
                    let mut paths = Vec::new();
                    while let Some(line) = read_line(&mut output)? {
                        if let Some(path) = line.strip_prefix(b"pathname=") {
                            paths.push(path.into());
                        }
                    }
                    let status = read_status(&mut output)?.unwrap_or_default();
                    send(Event::Listed(paths, status))?;
                }
            }
        }
        Ok(())
    })();
    if let Err(Stop::Broken(failure)) = result {
        events.send(Event::Broken(failure)).ok();
    }
    // Dropping `input` and `output` here closes both, so that the process can exit.
}

/// The version handshake and the capabilities, as git's `sub-process.c` has them.
fn handshake(
    input: &mut impl Write,
    output: &mut impl Read,
) -> Result<HashSet<&'static str>, Stop> {
    const OFFERED: [&str; 3] = ["clean", "smudge", "delay"];
    write_text(input, b"git-filter-client")?;
    write_text(input, b"version=2")?;
    write_flush(input)?;
    input.flush()?;
    let expect = |line: Option<BString>, expected: &str| match line {
        Some(line) if line == expected => Ok(()),
        _ => Err(violation(format!(
            "the process did not answer with '{expected}'"
        ))),
    };
    expect(read_line(output)?, "git-filter-server")?;
    expect(read_line(output)?, "version=2")?;
    if read_line(output)?.is_some() {
        return Err(violation("the process offered more than one version"));
    }

    for capability in OFFERED {
        write_text(input, format!("capability={capability}").as_bytes())?;
    }
    write_flush(input)?;
    input.flush()?;
    let mut capabilities = HashSet::new();
    while let Some(line) = read_line(output)? {
        let Some(name) = line.strip_prefix(b"capability=") else {
            continue;
        };
        match OFFERED.iter().find(|offered| offered.as_bytes() == name) {
            Some(offered) => {
                capabilities.insert(*offered);
            }
            None => {
                return Err(violation(format!(
                    "the process asked for the capability '{}', which was not offered",
                    name.as_bstr()
                )));
            }
        }
    }
    Ok(capabilities)
}

/// Read a list of lines up to a flush, and return the value of its last `status=` line, if any.
fn read_status(output: &mut impl Read) -> Result<Option<BString>, Stop> {
    let mut status = None;
    while let Some(line) = read_line(output)? {
        if let Some(value) = line.strip_prefix(b"status=") {
            status = Some(value.into());
        }
    }
    Ok(status)
}

fn write_packet(out: &mut (impl Write + ?Sized), data: &[u8]) -> std::io::Result<()> {
    debug_assert!(!data.is_empty() && data.len() <= MAX_PACKET_DATA);
    write!(out, "{:04x}", data.len() + 4)?;
    out.write_all(data)
}

fn write_text(out: &mut impl Write, text: &[u8]) -> std::io::Result<()> {
    let mut line = text.to_vec();
    line.push(b'\n');
    write_packet(out, &line)
}

fn write_flush(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(b"0000")
}

/// Read a packet: its data, or `None` for a flush.
fn read_packet(input: &mut impl Read) -> Result<Option<Vec<u8>>, Stop> {
    let mut length = [0; 4];
    read_exact(input, &mut length)?;
    let length = std::str::from_utf8(&length)
        .ok()
        .filter(|length| length.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .and_then(|length| usize::from_str_radix(length, 16).ok())
        .ok_or_else(|| violation("the process sent a packet without a valid length"))?;
    match length {
        0 => Ok(None),
        1..=4 => Err(violation(
            "the process sent a packet that is empty or special",
        )),
        _ if length > MAX_PACKET_DATA + 4 => {
            Err(violation("the process sent a packet that is too long"))
        }
        _ => {
            let mut data = vec![0; length - 4];
            read_exact(input, &mut data)?;
            Ok(Some(data))
        }
    }
}

/// Read a text packet without its newline, or `None` for a flush.
fn read_line(input: &mut impl Read) -> Result<Option<BString>, Stop> {
    Ok(read_packet(input)?.map(|mut data| {
        if data.last() == Some(&b'\n') {
            data.pop();
        }
        data.into()
    }))
}

fn read_exact(input: &mut impl Read, buf: &mut [u8]) -> Result<(), Stop> {
    input.read_exact(buf).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            violation("the process exited or closed its output")
        } else {
            Stop::from(err)
        }
    })
}

/// A directory in the git directory for the output of drivers, removed with everything in it when
/// dropped. git never looks at its name.
pub(crate) struct Temporary {
    dir: PathBuf,
}

impl Temporary {
    pub(crate) fn create(git_dir: &Path) -> Result<Temporary, Error> {
        let base = format!(
            "gitperoxide-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos())
        );
        for attempt in 0..100 {
            let dir = git_dir.join(format!("{base}-{attempt}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Temporary { dir }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(Error::Worktree(err)),
            }
        }
        Err(Error::Worktree(std::io::Error::other(
            "could not create a temporary directory in the git directory",
        )))
    }

    /// The path of the `index`th file.
    pub(crate) fn file(&self, index: usize) -> PathBuf {
        self.dir.join(index.to_string())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_expand_as_git_does() {
        let cases: &[(&str, &str, &str)] = &[
            ("cat", "a", "cat"),
            ("tool %f", "a b", "tool 'a b'"),
            (
                "tool %f %f",
                "it's!",
                "tool 'it'\\''s'\\!'' 'it'\\''s'\\!''",
            ),
            ("tool %% %x %", "a", "tool % %x %"),
            ("%f%%f", "p", "'p'%f"),
        ];
        for (template, path, expected) in cases {
            assert_eq!(
                expand(template.as_bytes().as_bstr(), path.as_bytes().as_bstr()),
                *expected,
                "{template} {path}"
            );
        }
    }

    #[test]
    fn booleans_read_as_git_reads_them() {
        for (value, expected) in [
            ("true", Some(true)),
            ("YES", Some(true)),
            ("On", Some(true)),
            ("false", Some(false)),
            ("", Some(false)),
            ("off", Some(false)),
            ("1", Some(true)),
            ("0", Some(false)),
            ("-2", Some(true)),
            ("00", Some(false)),
            ("0x1", None),
            ("1k", None),
            ("maybe", None),
            ("-", None),
        ] {
            assert_eq!(parse_boolean(value.into()), expected, "{value:?}");
        }
    }

    #[test]
    fn packets_round_trip() {
        let mut out = Vec::new();
        write_text(&mut out, b"version=2").unwrap();
        write_flush(&mut out).unwrap();
        write_packet(&mut out, &[0xff; 3]).unwrap();
        assert_eq!(&out[..18], b"000eversion=2\n0000");
        let mut input = out.as_slice();
        assert_eq!(
            read_line(&mut input).ok().flatten(),
            Some("version=2".into())
        );
        assert!(matches!(read_line(&mut input), Ok(None)));
        assert_eq!(read_packet(&mut input).ok().flatten(), Some(vec![0xff; 3]));
        assert!(matches!(read_packet(&mut input), Err(Stop::Broken(_))));
        for invalid in [&b"0004"[..], b"0001", b"zzzz", b"fff5", b"0008ab"] {
            assert!(
                matches!(read_packet(&mut &invalid[..]), Err(Stop::Broken(_))),
                "{:?}",
                invalid.as_bstr()
            );
        }
    }
}
