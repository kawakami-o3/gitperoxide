//! Runs gitperoxide's `switch` or `detach` in the repository at the current directory, for the
//! scenarios in `tests/switch.rs`, and prints the result.
//!
//! Usage: `gitperoxide-switch (switch <full ref name> | detach <hex id>) (safe | force)`

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [kind, target, mode] = args.as_slice() else {
        eprintln!("usage: gitperoxide-switch (switch <ref> | detach <id>) (safe | force)");
        std::process::exit(2);
    };
    print!(
        "{}",
        gitperoxide_testsuite::switch::run_and_encode(kind, target, mode)
    );
}
