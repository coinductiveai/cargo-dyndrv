//! Runs one test executable as `cargo test` would, inside a derivation.
//!
//! Usage: `test-run <package source> <executable> <out> [test arguments...]`
//!
//! Cargo runs a test from its package directory, which a test may write to.
//! The package source is a read-only store path, so the test runs in a
//! writable copy of it. `CARGO_MANIFEST_DIR` names that copy at run time.
//! What the test printed is kept in `<out>/log`.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

/// Where tests built for a derivation find `CARGO_TARGET_TMPDIR`. The path is
/// baked in at compile time, so it is the same in every test derivation.
const TARGET_TMPDIR: &str = "/build/cargo-target-tmpdir";

fn copy_writable(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_writable(&entry.path(), &target)?;
        } else if file_type.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
            let mut permissions = fs::metadata(&target)?.permissions();
            permissions.set_mode(permissions.mode() | 0o200);
            fs::set_permissions(&target, permissions)?;
        }
    }
    let mut permissions = fs::metadata(to)?.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(to, permissions)
}

fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args_os().skip(1);
    let mut next = |what: &str| {
        args.next()
            .ok_or_else(|| format!("missing {what} argument"))
    };
    let source = PathBuf::from(next("package source")?);
    let executable = PathBuf::from(next("executable")?);
    let out = PathBuf::from(next("out")?);
    let test_args: Vec<_> = args.collect();

    let build_top = std::env::var_os("NIX_BUILD_TOP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let package = build_top.join("package");
    copy_writable(&source, &package).map_err(|e| format!("copying the package: {e}"))?;
    fs::create_dir_all(TARGET_TMPDIR).map_err(|e| format!("creating {TARGET_TMPDIR}: {e}"))?;
    fs::create_dir_all(&out).map_err(|e| format!("creating {}: {e}", out.display()))?;

    let output = Command::new(&executable)
        .args(&test_args)
        .current_dir(&package)
        .env("CARGO_MANIFEST_DIR", &package)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("running {}: {e}", executable.display()))?;

    io::stdout()
        .write_all(&output.stdout)
        .map_err(|e| e.to_string())?;
    io::stderr()
        .write_all(&output.stderr)
        .map_err(|e| e.to_string())?;
    let mut log = output.stdout;
    log.extend_from_slice(&output.stderr);
    fs::write(out.join("log"), log).map_err(|e| format!("writing the log: {e}"))?;

    if output.status.success() {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(format!(
            "{} failed: {}",
            executable.display(),
            output.status
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("test-run: {message}");
            ExitCode::FAILURE
        }
    }
}
