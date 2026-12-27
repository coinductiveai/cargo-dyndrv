use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

fn push_arg(file: &mut File, flag: &str, value: &str) -> io::Result<()> {
    // write_all_vectored is unstable, unfortunately. easiest to do this
    // flag files are utf-8, trailing newlines are fine
    file.write_all(format!("{}\n{}\n", flag, value).as_bytes())
}

fn push_metadata(file: &mut File, links_key: &str, key: &str, value: &str) -> io::Result<()> {
    file.write_all(format!("DEP_{}_{}={}\n", links_key, key.to_uppercase(), value).as_bytes())
}

fn is_valid_bin_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != "."
        && name != ".."
}

struct DirectiveFiles {
    immediate: File,
    transitive: File,
    link_bins: File,
    link_bin_dir: PathBuf,
    link_bin: HashMap<String, File>,
    link_tests: File,
    link_examples: File,
    link_cdylib: File,
    env: File,
    metadata: Option<File>,
    links_key: String,
}

impl DirectiveFiles {
    fn create(flags_dir: &Path, links_key: String, bin_targets: &str) -> io::Result<Self> {
        let link_bin_dir = flags_dir.join("args-link-bin");
        std::fs::create_dir(&link_bin_dir)?;

        let mut link_bin = HashMap::new();
        for bin_name in bin_targets.split(',').filter(|s| is_valid_bin_name(s)) {
            if !link_bin.contains_key(bin_name) {
                let file = File::create_new(link_bin_dir.join(bin_name))?;
                link_bin.insert(bin_name.to_owned(), file);
            }
        }

        let metadata = if !links_key.is_empty() {
            Some(File::create_new(flags_dir.join("metadata"))?)
        } else {
            None
        };

        Ok(Self {
            immediate: File::create_new(flags_dir.join("args-immediate"))?,
            transitive: File::create_new(flags_dir.join("args-transitive"))?,
            link_bins: File::create_new(flags_dir.join("args-link-bins"))?,
            link_bin_dir,
            link_bin,
            link_tests: File::create_new(flags_dir.join("args-link-tests"))?,
            link_examples: File::create_new(flags_dir.join("args-link-examples"))?,
            link_cdylib: File::create_new(flags_dir.join("args-link-cdylib"))?,
            // must be separate since --env-set is unstable
            env: File::create_new(flags_dir.join("env"))?,
            // separate from env since it gets set in different packages
            metadata,
            links_key,
        })
    }

    fn process_output<R: BufRead, W: io::Write>(
        &mut self,
        reader: R,
        mut echo: W,
    ) -> io::Result<Option<String>> {
        let mut error_msg = None;

        for line in reader.lines() {
            // technically using a string here means we're limiting args,
            // but cargo also forces args to be valid utf-8
            let line = line?;
            writeln!(echo, "{}", line)?;
            let Some(rest) = line.strip_prefix("cargo:") else {
                continue;
            };
            // some commands work with either cargo:command or cargo::command, easiest to allow both
            let rest = rest.strip_prefix(":").unwrap_or(rest);

            let Some((key, value)) = rest.split_once('=') else {
                continue;
            };

            match key {
                "rustc-link-arg" => {
                    push_arg(&mut self.transitive, "-C", &format!("link-arg={}", value))?
                }
                "rustc-link-arg-bins" => {
                    push_arg(&mut self.link_bins, "-C", &format!("link-arg={}", value))?
                }
                "rustc-link-arg-bin" => {
                    // Keep nested `if`s for Nix `buildRustCrate` compatibility (no Rust 2024 let-chains).
                    #[allow(clippy::collapsible_if)]
                    if let Some((bin_name, flag)) = value.split_once('=') {
                        if is_valid_bin_name(bin_name) {
                            let file = match self.link_bin.entry(bin_name.to_owned()) {
                                std::collections::hash_map::Entry::Occupied(entry) => {
                                    entry.into_mut()
                                }
                                std::collections::hash_map::Entry::Vacant(entry) => {
                                    let file = File::create_new(self.link_bin_dir.join(bin_name))?;
                                    entry.insert(file)
                                }
                            };
                            push_arg(file, "-C", &format!("link-arg={}", flag))?;
                        }
                    }
                }
                "rustc-link-arg-tests" => {
                    push_arg(&mut self.link_tests, "-C", &format!("link-arg={}", value))?
                }
                "rustc-link-arg-examples" => push_arg(
                    &mut self.link_examples,
                    "-C",
                    &format!("link-arg={}", value),
                )?,
                "rustc-link-arg-cdylib" | "rustc-cdylib-link-arg" => {
                    push_arg(&mut self.link_cdylib, "-C", &format!("link-arg={}", value))?
                }
                "rustc-link-lib" => push_arg(&mut self.transitive, "-l", value)?,
                "rustc-link-search" => push_arg(&mut self.transitive, "-L", value)?,
                "rustc-cfg" => push_arg(&mut self.immediate, "--cfg", value)?,
                // cargo-dyndrv passes cargo's --check-cfg flags, so the cfgs a
                // build script declares must reach rustc too.
                "rustc-check-cfg" => push_arg(&mut self.immediate, "--check-cfg", value)?,
                "rustc-flags" => self
                    .transitive
                    .write_all(value.replace(' ', "\n").as_bytes())?,
                "rustc-env" => {
                    // the lines format already disallows variables with newlines,
                    // might as well use it as a separator
                    self.env.write_all(format!("{}\n", value).as_bytes())?;
                }
                "error" => {
                    error_msg = Some(value.to_string());
                }
                "metadata" => {
                    // Keep nested `if`s for Nix `buildRustCrate` compatibility (no Rust 2024 let-chains).
                    #[allow(clippy::collapsible_if)]
                    if let Some(metadata_file) = &mut self.metadata {
                        if let Some((key, value)) = value.split_once('=') {
                            push_metadata(metadata_file, &self.links_key, key, value)?;
                        }
                    }
                }
                key => {
                    if let Some(metadata_file) = &mut self.metadata {
                        push_metadata(metadata_file, &self.links_key, key, value)?;
                    }
                }
            }
        }

        Ok(error_msg)
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args();
    args.next().expect("more than 0 arguments");
    // nix derivations can't set cwd, do it ourselves
    let cwd = args.next().expect("crate root argument");

    let links_key = args.next().expect("links key argument").to_uppercase();
    let bin_targets = args.next().expect("bin targets argument");
    let flags_dir: PathBuf = args.next().expect("flags directory argument").into();
    let out_dir: PathBuf = args.next().expect("out directory argument").into();
    let executable: PathBuf = args.next().expect("executable argument").into();

    std::fs::create_dir(&flags_dir).expect("creating flags directory");
    std::fs::create_dir(&out_dir).expect("creating out directory");

    let mut files =
        DirectiveFiles::create(&flags_dir, links_key, &bin_targets).expect("creating flag files");

    let mut child = Command::new(executable)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .current_dir(cwd)
        .env("OUT_DIR", &out_dir)
        .spawn()
        .expect("could not start process");

    let reader = BufReader::new(child.stdout.take().unwrap());
    let error_msg = files
        .process_output(reader, io::stdout())
        .expect("could not process build script output");

    let exit_code = child
        .wait()
        .expect("could not wait for process")
        .code()
        .unwrap_or(0);

    if let Some(msg) = error_msg {
        println!("Build script error: {}", msg);
        ExitCode::FAILURE
    } else {
        (exit_code as u8).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "build-wrap-test-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scoped_link_args_are_routed_to_dedicated_files() {
        let flags_dir = temp_dir("scoped");
        let mut files = DirectiveFiles::create(&flags_dir, "MYLIB".to_owned(), "app,tool").unwrap();

        let script_output = "\
cargo:rustc-link-arg=-Wl,--as-needed
cargo::rustc-link-arg-bins=-Wl,-rpath,/bins
cargo::rustc-link-arg-bin=app=-Wl,--dynamic-linker=/lib/ld.so
cargo:rustc-link-arg-bin=extra=-Wl,-z,now
cargo:rustc-link-arg-tests=-Wl,--export-dynamic
cargo::rustc-link-arg-examples=-Wl,-rpath,/examples
cargo::rustc-link-arg-cdylib=-Wl,-soname,libfoo.so.1
cargo:rustc-cdylib-link-arg=-Wl,--version-script=foo.map
cargo:rustc-cfg=feature_x
";

        let mut echoed = Vec::new();
        let err = files
            .process_output(Cursor::new(script_output), &mut echoed)
            .unwrap();
        assert!(err.is_none());
        drop(files);

        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-transitive")).unwrap(),
            "-C\nlink-arg=-Wl,--as-needed\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-bins")).unwrap(),
            "-C\nlink-arg=-Wl,-rpath,/bins\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-bin/app")).unwrap(),
            "-C\nlink-arg=-Wl,--dynamic-linker=/lib/ld.so\n"
        );
        // Pre-created empty file for declared bin target without directives.
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-bin/tool")).unwrap(),
            ""
        );
        // Dynamically created file for undeclared bin target.
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-bin/extra")).unwrap(),
            "-C\nlink-arg=-Wl,-z,now\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-tests")).unwrap(),
            "-C\nlink-arg=-Wl,--export-dynamic\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-examples")).unwrap(),
            "-C\nlink-arg=-Wl,-rpath,/examples\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-link-cdylib")).unwrap(),
            "-C\nlink-arg=-Wl,-soname,libfoo.so.1\n-C\nlink-arg=-Wl,--version-script=foo.map\n"
        );
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("args-immediate")).unwrap(),
            "--cfg\nfeature_x\n"
        );
        // Scoped link-arg directives must not leak into links metadata.
        assert_eq!(
            std::fs::read_to_string(flags_dir.join("metadata")).unwrap(),
            ""
        );

        std::fs::remove_dir_all(&flags_dir).unwrap();
    }
}
