//! A filter driver for the scenarios in `tests/filter.rs`, configured the same way for git and
//! for gitperoxide.
//!
//! The conversion is reversible: smudge puts the line `smudged` before the content, and clean
//! takes it away again, so that `git status` finds converted files unchanged.
//!
//! Usage:
//!
//! - `gitperoxide-filter single (smudge | clean) [options] [args...]`: a `smudge` or `clean`
//!   command. The arguments, such as the path that `%f` gives, are logged.
//! - `gitperoxide-filter process [options]`: a `process` that speaks the long-running filter
//!   protocol.
//!
//! Options:
//!
//! - `--log <file>`: append a line per request to `file`.
//! - `--fail <path>`: fail for `path` (a single command exits with 1, a process answers
//!   `error`). `--fail '*'` fails for every path.
//! - `--abort <path>`: answer `abort` for `path`.
//! - `--die <path>`: exit in the middle of the answer for `path`.
//! - `--die-fetching <path>`: exit when `path` is fetched after a delay.
//! - `--die-delaying <path>`: delay `path` and exit.
//! - `--claim <path>`: name `path` in the first list, whether it was delayed or not.
//! - `--linger`: a process answers, but does not exit once its input ends.
//! - `--bad-status <path>`: answer an unknown status for `path`.
//! - `--hang`: never answer, or with `--hang-on <path>`, only for `path` (`list` for the list
//!   of delayed files).
//! - `--caps <list>`: the capabilities to accept, of `clean,smudge,delay` (default all).
//! - `--delay`: delay every file it may delay, and return them in reverse order, two lists at
//!   most at a time.
//! - `--lose <path>`: delay `path` and never return it.
//! - `--unknown`: name a path it did not delay in the first list.
//! - `--skip-input`: a single command exits without reading its input.
//! - `--touch <file>`: write to `file` before answering.
//! - `--pid <file>`: append the process id to `file` when starting.
//!
//! Hanging stops after 20 seconds, so that a driver left behind by a test ends.

use std::collections::HashSet;
use std::io::{Read, Write};

#[derive(Default)]
struct Options {
    log: Option<String>,
    fail: Vec<String>,
    abort: Vec<String>,
    die: Vec<String>,
    die_fetching: Vec<String>,
    die_delaying: Vec<String>,
    claim: Vec<String>,
    linger: bool,
    bad_status: Vec<String>,
    hang: bool,
    hang_on: Vec<String>,
    caps: Option<Vec<String>>,
    delay: bool,
    lose: Vec<String>,
    unknown: bool,
    skip_input: bool,
    touch: Option<String>,
    pid: Option<String>,
    args: Vec<String>,
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Options {
        let mut options = Options::default();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            let mut value = || args.next().expect("a value");
            match arg.as_str() {
                "--log" => options.log = Some(value()),
                "--fail" => options.fail.push(value()),
                "--abort" => options.abort.push(value()),
                "--die" => options.die.push(value()),
                "--die-fetching" => options.die_fetching.push(value()),
                "--die-delaying" => options.die_delaying.push(value()),
                "--claim" => options.claim.push(value()),
                "--linger" => options.linger = true,
                "--bad-status" => options.bad_status.push(value()),
                "--hang" => options.hang = true,
                "--hang-on" => options.hang_on.push(value()),
                "--caps" => options.caps = Some(value().split(',').map(String::from).collect()),
                "--delay" => options.delay = true,
                "--lose" => options.lose.push(value()),
                "--unknown" => options.unknown = true,
                "--skip-input" => options.skip_input = true,
                "--touch" => options.touch = Some(value()),
                "--pid" => options.pid = Some(value()),
                _ => options.args.push(arg),
            }
        }
        if let Some(file) = &options.pid {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
                .expect("open the pid file");
            writeln!(file, "{}", std::process::id()).expect("write the pid file");
        }
        options
    }

    fn log(&self, line: &str) {
        if let Some(log) = &self.log {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .expect("open the log");
            writeln!(file, "{line}").expect("write the log");
        }
    }

    fn matches(list: &[String], path: &str) -> bool {
        list.iter().any(|item| item == path || item == "*")
    }
}

fn hang() -> ! {
    std::thread::sleep(std::time::Duration::from_secs(20));
    std::process::exit(1);
}

/// Write to the `--touch` file.
fn touch(options: &Options) {
    if let Some(file) = &options.touch {
        std::fs::write(file, "touched\n").expect("touch");
    }
}

fn smudge(data: &[u8]) -> Vec<u8> {
    let mut out = b"smudged\n".to_vec();
    out.extend_from_slice(data);
    out
}

fn clean(data: &[u8]) -> Vec<u8> {
    data.strip_prefix(b"smudged\n").unwrap_or(data).to_vec()
}

fn convert(command: &str, data: &[u8]) -> Vec<u8> {
    match command {
        "smudge" => smudge(data),
        _ => clean(data),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let kind = args.next().expect("single or process");
    match kind.as_str() {
        "single" => {
            let command = args.next().expect("smudge or clean");
            single(&command, &Options::parse(args));
        }
        "process" => process(&Options::parse(args)),
        _ => panic!("unknown kind {kind}"),
    }
}

fn single(command: &str, options: &Options) {
    let path = options.args.first().cloned().unwrap_or_default();
    options.log(&format!("{command} {}", options.args.join(" ")));
    if options.hang || Options::matches(&options.hang_on, &path) {
        hang();
    }
    if options.skip_input {
        std::io::stdout().write_all(b"skipped\n").expect("write");
        return;
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).expect("read");
    touch(options);
    if Options::matches(&options.fail, &path) {
        std::io::stdout().write_all(b"partial").ok();
        std::process::exit(1);
    }
    std::io::stdout()
        .write_all(&convert(command, &input))
        .expect("write");
}

struct Packets<R, W> {
    input: R,
    output: W,
    linger: bool,
}

impl<R: Read, W: Write> Packets<R, W> {
    /// A packet, `None` for a flush; exits at the end of the input.
    fn read(&mut self) -> Option<Vec<u8>> {
        let mut length = [0; 4];
        if self.input.read_exact(&mut length).is_err() {
            if self.linger {
                hang();
            }
            std::process::exit(0);
        }
        let length = usize::from_str_radix(std::str::from_utf8(&length).unwrap(), 16).unwrap();
        if length == 0 {
            return None;
        }
        let mut data = vec![0; length - 4];
        self.input.read_exact(&mut data).expect("read a packet");
        Some(data)
    }

    fn read_lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(data) = self.read() {
            let line = String::from_utf8(data).expect("UTF-8 lines");
            lines.push(line.strip_suffix('\n').unwrap_or(&line).to_owned());
        }
        lines
    }

    fn read_content(&mut self) -> Vec<u8> {
        let mut content = Vec::new();
        while let Some(data) = self.read() {
            content.extend_from_slice(&data);
        }
        content
    }

    fn write(&mut self, data: &[u8]) {
        write!(self.output, "{:04x}", data.len() + 4).expect("write");
        self.output.write_all(data).expect("write");
    }

    fn line(&mut self, line: &str) {
        self.write(format!("{line}\n").as_bytes());
    }

    fn flush(&mut self) {
        self.output.write_all(b"0000").expect("write");
        self.output.flush().expect("write");
    }

    fn content(&mut self, data: &[u8]) {
        for chunk in data.chunks(65516) {
            self.write(chunk);
        }
        self.flush();
    }
}

fn process(options: &Options) {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut io = Packets {
        input: stdin.lock(),
        output: stdout.lock(),
        linger: options.linger,
    };
    options.log("start");
    let hello = io.read_lines();
    assert_eq!(hello, ["git-filter-client", "version=2"]);
    io.line("git-filter-server");
    io.line("version=2");
    io.flush();
    let offered: Vec<String> = io
        .read_lines()
        .iter()
        .filter_map(|line| line.strip_prefix("capability=").map(String::from))
        .collect();
    for capability in &offered {
        if options
            .caps
            .as_ref()
            .is_none_or(|caps| caps.contains(capability))
        {
            io.line(&format!("capability={capability}"));
        }
    }
    io.flush();

    // Delayed paths, with their converted content.
    let mut delayed: Vec<(String, Vec<u8>)> = Vec::new();
    let mut listed = 0;
    let mut returned: HashSet<String> = HashSet::new();
    loop {
        let request = io.read_lines();
        let command = request
            .iter()
            .find_map(|line| line.strip_prefix("command="))
            .expect("a command")
            .to_owned();
        if command == "list_available_blobs" {
            options.log("list");
            if options.hang || Options::matches(&options.hang_on, "list") {
                hang();
            }
            let ready: Vec<String> = delayed
                .iter()
                .rev()
                .map(|(path, _)| path.clone())
                .filter(|path| !Options::matches(&options.lose, path) && !returned.contains(path))
                .take(2)
                .collect();
            for path in &ready {
                io.line(&format!("pathname={path}"));
                returned.insert(path.clone());
            }
            if options.unknown && listed == 0 {
                io.line("pathname=not-delayed");
            }
            if listed == 0 {
                for path in &options.claim {
                    io.line(&format!("pathname={path}"));
                }
            }
            listed += 1;
            io.flush();
            io.line("status=success");
            io.flush();
            continue;
        }
        let headers: Vec<&String> = request
            .iter()
            .filter(|line| !line.starts_with("command="))
            .collect();
        let path = request
            .iter()
            .find_map(|line| line.strip_prefix("pathname="))
            .expect("a path")
            .to_owned();
        let can_delay = request.iter().any(|line| line == "can-delay=1");
        let content = io.read_content();
        options.log(&format!(
            "{command} {} size={}",
            headers
                .iter()
                .map(|header| header.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            content.len()
        ));
        if options.hang || Options::matches(&options.hang_on, &path) {
            hang();
        }
        touch(options);
        let fetching = !can_delay && delayed.iter().any(|(delayed, _)| *delayed == path);
        if Options::matches(&options.die, &path)
            || (fetching && Options::matches(&options.die_fetching, &path))
        {
            io.line("status=success");
            io.flush();
            io.write(b"half");
            io.output.flush().ok();
            std::process::exit(1);
        }
        let status = if Options::matches(&options.fail, &path) {
            Some("error")
        } else if Options::matches(&options.abort, &path) {
            Some("abort")
        } else if Options::matches(&options.bad_status, &path) {
            Some("strange")
        } else {
            None
        };
        if let Some(status) = status {
            io.line(&format!("status={status}"));
            io.flush();
            continue;
        }
        if can_delay && (options.delay || Options::matches(&options.lose, &path)) {
            let die = Options::matches(&options.die_delaying, &path);
            delayed.push((path, convert(&command, &content)));
            io.line("status=delayed");
            io.flush();
            if die {
                std::process::exit(1);
            }
            continue;
        }
        let output = match delayed.iter().find(|(delayed, _)| *delayed == path) {
            Some((_, output)) if content.is_empty() => output.clone(),
            _ => convert(&command, &content),
        };
        io.line("status=success");
        io.flush();
        io.content(&output);
        // An empty list keeps the status.
        io.flush();
    }
}
