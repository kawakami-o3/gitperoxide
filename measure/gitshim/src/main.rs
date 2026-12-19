//! Stands in for git on PATH: runs the real git and records how long it took.
//! Each line of $GITSHIM_LOG: <start µs> <end µs> <args...>
use std::io::Write;
use std::process::{exit, Command};
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()
}

fn main() {
    let real = std::env::var_os("GITSHIM_REAL").expect("GITSHIM_REAL");
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let start = now();
    let status = Command::new(real).args(&args).status().expect("spawn git");
    let end = now();
    if let Some(log) = std::env::var_os("GITSHIM_LOG") {
        let words: Vec<String> = args.iter().take(4).map(|a| a.to_string_lossy().replace(' ', "_")).collect();
        let line = format!("{start} {end} {}\n", words.join(" "));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    exit(status.code().unwrap_or(1));
}
