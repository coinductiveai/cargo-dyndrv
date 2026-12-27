//! Gathers many derivation outputs into one: `collect <out> <paths...>`.
//!
//! The paths are the inputs that must be built for this output to exist, such
//! as every clippy run or test run of a workspace. `<out>` lists them.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(out) = args.next() else {
        eprintln!("collect: missing out argument");
        return ExitCode::FAILURE;
    };
    let mut listing = Vec::new();
    for path in args {
        listing.extend_from_slice(path.as_encoded_bytes());
        listing.push(b'\n');
    }
    match std::fs::write(&out, listing) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("collect: writing {}: {error}", out.display());
            ExitCode::FAILURE
        }
    }
}
