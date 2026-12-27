use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt::Display,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

use cargo_metadata::MetadataCommand;
use color_eyre::eyre::{self, ContextCompat, OptionExt as _, WrapErr as _};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::{
    derivation::{Derivation, DerivationOutput},
    derived_path::SingleDerivedPath,
    placeholder::Placeholder,
};
use harmonia_store_path::{FromStoreDirStr, StoreDir, StorePath, StorePathName};
use harmonia_store_remote::HandshakeDaemonStore as _;
use harmonia_utils_hash::Algorithm::SHA256;

use crate::{
    lto::Lto,
    manifest::Manifest,
    rustflags::RustFlags,
    store::{DrvKind, OUTPUT_FLAGS, OUTPUT_OUT, PLATFORM},
    tools::Tools,
    unit_graph::{CompileMode, Unit, UnitGraph},
    util::{CloneBytes as _, IntoBytes as _},
};

mod lto;
mod manifest;
mod metadata_hash;
mod package_files;
mod rustflags;
mod store;
mod tools;
mod unit_graph;
mod util;

const SCRIPT_IMMEDIATE_ARGS: &str = "args-immediate";
const SCRIPT_TRANSITIVE_ARGS: &str = "args-transitive";
const SCRIPT_LINK_ARG_BINS: &str = "args-link-bins";
const SCRIPT_LINK_ARG_BIN_DIR: &str = "args-link-bin";
const SCRIPT_LINK_ARG_TESTS: &str = "args-link-tests";
const SCRIPT_LINK_ARG_EXAMPLES: &str = "args-link-examples";
const SCRIPT_LINK_ARG_CDYLIB: &str = "args-link-cdylib";
const SCRIPT_IMMEDIATE_ENV: &str = "env";
const SCRIPT_METADATA_ENV: &str = "metadata";

/// `CARGO_TARGET_TMPDIR` for integration tests. Cargo bakes it in at compile
/// time; `test-run` creates it before running a test.
const TARGET_TMPDIR: &str = "/build/cargo-target-tmpdir";

/// What to turn the cargo invocation into.
enum Action {
    /// `cargo build`: one output per root unit.
    Build,
    /// Every test executable of `cargo test --no-run`, built and run with
    /// these arguments.
    Test { test_args: Vec<String> },
    /// clippy over every local unit of `cargo build --all-targets`, unless
    /// the arguments select targets: what `cargo clippy --all-targets` lints.
    /// The arguments go to clippy-driver, such as `-D warnings`.
    Clippy { clippy_args: Vec<String> },
}

impl Action {
    /// Splits `cargo-dyndrv <command> [cargo args] [-- args]` into the
    /// action and the arguments for cargo's unit graph.
    fn parse(args: &[String]) -> eyre::Result<(Self, Vec<String>)> {
        let (cargo_args, extra) = match args.iter().position(|arg| arg == "--") {
            Some(split) => (&args[..split], args[split + 1..].to_vec()),
            None => (args, Vec::new()),
        };
        let Some((command, rest)) = cargo_args.split_first() else {
            eyre::bail!("usage: cargo-dyndrv <build|test|clippy> [cargo args] [-- args]");
        };
        let test_graph = |rest: &[String]| {
            let mut args = vec!["test".to_owned(), "--no-run".to_owned()];
            args.extend(rest.iter().filter(|arg| *arg != "--no-run").cloned());
            args
        };
        // Lints are checked on the build graph, the twin of `cargo clippy`'s
        // check graph: cargo's check graph does not say which units are test
        // builds (see `CompileMode::Check`), and its dependencies would be
        // metadata-only builds that nothing else shares.
        let lint_graph = |rest: &[String]| {
            const TARGET_SELECTION: &[&str] = &[
                "--lib",
                "--bin",
                "--bins",
                "--example",
                "--examples",
                "--test",
                "--tests",
                "--bench",
                "--benches",
                "--all-targets",
            ];
            let mut args = vec!["build".to_owned()];
            let selects = rest.iter().any(|arg| {
                let flag = arg.split('=').next().unwrap_or(arg);
                TARGET_SELECTION.contains(&flag)
            });
            if !selects {
                args.push("--all-targets".to_owned());
            }
            args.extend(rest.iter().cloned());
            args
        };
        match command.as_str() {
            "build" if extra.is_empty() => Ok((Action::Build, cargo_args.to_vec())),
            "build" => eyre::bail!("cargo-dyndrv build takes no arguments after --"),
            "test" => Ok((Action::Test { test_args: extra }, test_graph(rest))),
            "clippy" => Ok((Action::Clippy { clippy_args: extra }, lint_graph(rest))),
            other => eyre::bail!("unsupported command `{other}`: expected build, test or clippy"),
        }
    }
}

/// The value of `--flag value` or `--flag=value` in cargo's arguments.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value);
        }
    }
    None
}

fn host_triple(rustc: &Path) -> eyre::Result<String> {
    let output = std::process::Command::new(rustc)
        .arg("-vV")
        .output()
        .wrap_err("running rustc -vV")?;
    if !output.status.success() {
        eyre::bail!("rustc -vV failed");
    }
    String::from_utf8(output.stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_eyre("rustc -vV did not report a host")
}

#[derive(Debug, Clone, Default)]
struct UnitCacheMeta {
    /// `lib<crate>` for a library, the name its rlib and rmeta files share.
    pub base_name: Option<String>,
    /// The unit runs a build script: its outputs are `OUT_DIR` and flags.
    pub custom_output: bool,
    pub has_links: bool,
}

#[derive(Debug, Clone)]
struct UnitCache {
    /// Full derivation (`rlib` for libraries, executable/`.so` for others, run drv for build scripts).
    pub drv_path: StorePath,
    /// Metadata-only (`-Z no-codegen`) derivation for pipelined library units (`lib` / `rlib`).
    /// Downstream libraries depend on this instead of `drv_path`.
    pub rmeta_drv_path: Option<StorePath>,
    /// Deterministic SHA-256 hex digest of Cargo's unit identity, used for `-C metadata=`.
    pub metadata_hash: String,
    pub meta: UnitCacheMeta,
    /// The package source the unit was built from.
    pub src_path: StorePath,
}

impl UnitCache {
    /// The derivation to depend on: the full artifact when linking, or the
    /// metadata-only derivation when pipelining a library.
    fn dep_drv_path(&self, needs_rlib: bool) -> &StorePath {
        if needs_rlib {
            &self.drv_path
        } else {
            self.rmeta_drv_path.as_ref().unwrap_or(&self.drv_path)
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct ExternConfig {
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub path: Vec<String>,
    #[serde(default, rename = "rustcFlags", alias = "rustc_flags")]
    pub rustc_flags: Vec<String>,
}

/// Builds a clean, deterministic Nix derivation name `<pkg>-<ver>` independent
/// of where the crate's source directory was unpacked.
fn clean_drv_name(name: &str, version: &str) -> String {
    let raw = format!("{name}-{version}");
    let mut sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '_' | '?' | '=') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.starts_with('.') {
        sanitized.replace_range(0..1, "_");
    }
    sanitized
}

/// Extracts native linker flags (`-L`, `-l`, `-C link-arg(s)=...`) from a
/// crate's `rustcFlags` so they can be propagated transitively to downstream
/// linking units (just as `cargo:rustc-link-search` / `cargo:rustc-link-lib`
/// from build scripts are).
fn extract_link_flags(flags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = flags.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "-L" | "-l" => {
                if let Some(val) = iter.next() {
                    out.push(flag.clone());
                    out.push(val.clone());
                }
            }
            "-C" => {
                if let Some(val) = iter.next()
                    && (val.starts_with("link-arg=") || val.starts_with("link-args="))
                {
                    out.push(flag.clone());
                    out.push(val.clone());
                }
            }
            other
                if other.starts_with("-L")
                    || other.starts_with("-l")
                    || other.starts_with("-Clink-arg=")
                    || other.starts_with("-Clink-args=") =>
            {
                out.push(flag.clone());
            }
            _ => {}
        }
    }
    out
}

fn apply_extern_env_and_inputs(
    extern_config: &ExternConfig,
    store_dir: &StoreDir,
    inputs: &mut BTreeSet<SingleDerivedPath>,
    env: &mut BTreeMap<bytes::Bytes, bytes::Bytes>,
    path: &mut bytes::BytesMut,
) -> eyre::Result<()> {
    for extra_input in &extern_config.inputs {
        let store_path = StorePath::from_store_dir_str(store_dir, extra_input)
            .wrap_err("Invalid store path in extra")?;
        inputs.insert(SingleDerivedPath::Opaque(store_path));
    }

    for (var, value) in &extern_config.env {
        env.insert(var.clone().into(), value.clone().into());
    }

    for item in &extern_config.path {
        path.extend_from_slice(b":");
        path.extend_from_slice(item.as_bytes());
    }
    Ok(())
}

fn order_units(
    all_transitive_deps: &mut HashMap<usize, BTreeSet<usize>>,
    ordered_units: &mut Vec<usize>,
    all_units: &[Unit],
    idx: usize,
) {
    if all_transitive_deps.contains_key(&idx) {
        return;
    }

    let mut transitive_deps = BTreeSet::new();
    let unit = &all_units[idx];
    for dep in &unit.dependencies {
        order_units(all_transitive_deps, ordered_units, all_units, dep.index);
        transitive_deps.append(&mut all_transitive_deps[&dep.index].clone());
        transitive_deps.insert(dep.index);
    }

    all_transitive_deps.insert(idx, transitive_deps);

    ordered_units.push(idx);
}

fn add_long<T: Display>(args: &mut VecDeque<bytes::Bytes>, option: &str, value: &T) {
    args.push_back(format!("--{}={}", option, value).into());
}

fn add_codegen<T: Display>(args: &mut VecDeque<bytes::Bytes>, option: &str, value: &T) {
    args.push_back("-C".into());
    args.push_back(format!("{}={}", option, value).into());
}

fn add_args<I, S>(args: &mut VecDeque<bytes::Bytes>, items: I)
where
    I: IntoIterator<Item = S>,
    S: Into<bytes::Bytes>,
{
    args.extend(items.into_iter().map(Into::into));
}

/// The package variables cargo sets for rustc and build scripts alike, as its
/// `Compilation::fill_env` does. `CARGO_MANIFEST_DIR` is the caller's, since
/// it names the package's store path.
fn add_metadata_env(
    env: &mut BTreeMap<bytes::Bytes, bytes::Bytes>,
    meta: &cargo_metadata::Package,
) {
    env.insert("CARGO_PKG_NAME".into(), meta.name.to_string().into());
    env.insert("CARGO_PKG_VERSION".into(), meta.version.to_string().into());
    env.insert(
        "CARGO_PKG_VERSION_MAJOR".into(),
        meta.version.major.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_MINOR".into(),
        meta.version.minor.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_PATCH".into(),
        meta.version.patch.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_PRE".into(),
        meta.version.pre.as_str().to_owned().into(),
    );

    // The manifest metadata cargo exports, empty when unset
    // (`workspace/manifest.rs`, `metadata_envs!`).
    let text = |value: Option<&str>| bytes::Bytes::from(value.unwrap_or_default().to_owned());
    env.insert(
        "CARGO_PKG_DESCRIPTION".into(),
        text(meta.description.as_deref()),
    );
    env.insert("CARGO_PKG_HOMEPAGE".into(), text(meta.homepage.as_deref()));
    env.insert(
        "CARGO_PKG_REPOSITORY".into(),
        text(meta.repository.as_deref()),
    );
    env.insert("CARGO_PKG_LICENSE".into(), text(meta.license.as_deref()));
    env.insert(
        "CARGO_PKG_LICENSE_FILE".into(),
        text(meta.license_file.as_ref().map(|path| path.as_str())),
    );
    env.insert("CARGO_PKG_AUTHORS".into(), meta.authors.join(":").into());
    env.insert(
        "CARGO_PKG_RUST_VERSION".into(),
        meta.rust_version
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default()
            .into(),
    );
    env.insert(
        "CARGO_PKG_README".into(),
        text(meta.readme.as_ref().map(|path| path.as_str())),
    );
}

/// Whether cargo treats the package as the user's own: a path package, whose
/// lints are not capped. Mirrors cargo's `Unit::is_local`.
fn is_local(meta: &cargo_metadata::Package) -> bool {
    meta.source.is_none()
}

/// Cargo's `envify`: `CARGO_FEATURE_*` and `CARGO_CFG_*` names.
fn envify(name: &str) -> String {
    name.to_uppercase().replace('-', "_")
}

/// Picks the crate type a downstream Rust crate links against when a library
/// target declares multiple crate types (e.g. `["cdylib", "rlib"]`).
fn link_crate_type(crate_types: &[String]) -> Option<&str> {
    crate_types
        .iter()
        .map(String::as_str)
        .find(|t| matches!(*t, "lib" | "rlib"))
        .or_else(|| {
            crate_types
                .iter()
                .map(String::as_str)
                .find(|t| matches!(*t, "dylib" | "proc-macro"))
        })
}

fn extern_declaration(
    needs_rlib: bool,
    extern_crate_name: &str,
    out_path: &Path,
    dep_base_name: &str,
    dep: &Unit,
) -> eyre::Result<String> {
    let extension = match link_crate_type(&dep.target.crate_types) {
        Some("lib" | "rlib") => {
            if needs_rlib {
                ".rlib"
            } else {
                ".rmeta"
            }
        }
        Some("dylib" | "proc-macro") => ".so",
        _ => "",
    };
    Ok(format!(
        "{}={}/{}{}",
        extern_crate_name,
        out_path.to_str().wrap_err("path not valid utf-8")?,
        dep_base_name,
        extension,
    ))
}

/// Returns the target-scoped build-script link-arg response files that apply
/// to `unit` (all immediate to the unit's own package).
fn scoped_link_arg_files(unit: &Unit, crate_types: &[&str], flags_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if unit.mode == CompileMode::Test || unit.target.kind.iter().any(|k| k == "test") {
        files.push(flags_dir.join(SCRIPT_LINK_ARG_TESTS));
    } else {
        if unit.target.kind.iter().any(|k| k == "bin") {
            files.push(flags_dir.join(SCRIPT_LINK_ARG_BINS));
            files.push(
                flags_dir
                    .join(SCRIPT_LINK_ARG_BIN_DIR)
                    .join(&unit.target.name),
            );
        }
        if unit.target.kind.iter().any(|k| k == "example") {
            files.push(flags_dir.join(SCRIPT_LINK_ARG_EXAMPLES));
        }
        if crate_types.contains(&"cdylib") {
            files.push(flags_dir.join(SCRIPT_LINK_ARG_CDYLIB));
        }
    }
    files
}

/// The profile flags of cargo's `build_base_args` (`src/compiler/mod.rs`)
/// for a unit compiled by rustc.
fn profile_args(
    args: &mut VecDeque<bytes::Bytes>,
    unit: &Unit,
    lto: Lto<'_>,
    harness: bool,
) -> eyre::Result<()> {
    let profile = &unit.profile;
    if unit.target.for_host() && !unit.target.is_custom_build() {
        add_codegen(args, "prefer-dynamic", &"yes");
    }
    if profile.opt_level != "0" {
        add_codegen(args, "opt-level", &profile.opt_level);
    }
    if profile.panic != "unwind" {
        add_codegen(args, "panic", &profile.panic);
    }
    if profile.panic == "immediate-abort" {
        add_args(args, ["-Z", "unstable-options"]);
    }
    add_args(args, lto.rustc_args());
    if let Some(backend) = &profile.codegen_backend {
        add_args(
            args,
            ["-Z".to_owned(), format!("codegen-backend={backend}")],
        );
    }
    if let Some(units) = profile.codegen_units {
        add_codegen(args, "codegen-units", &units);
    }
    if profile.debuginfo.is_on() {
        add_codegen(args, "debuginfo", &profile.debuginfo);
        if let Some(split) = &profile.split_debuginfo {
            add_codegen(args, "split-debuginfo", split);
        }
    }
    if !profile.trim_paths.is_none() {
        eyre::bail!(
            "{}: trim-paths is not supported; store paths are already fixed",
            unit.pkg_id
        );
    }
    add_args(args, profile.rustflags.iter().cloned());

    // `-C overflow-checks` follows `-C debug-assertions`, and both follow the
    // opt-level, so only what differs is passed, as cargo does.
    if profile.opt_level != "0" {
        if profile.debug_assertions {
            add_codegen(args, "debug-assertions", &"on");
            if !profile.overflow_checks {
                add_codegen(args, "overflow-checks", &"off");
            }
        } else if profile.overflow_checks {
            add_codegen(args, "overflow-checks", &"on");
        }
    } else if !profile.debug_assertions {
        add_codegen(args, "debug-assertions", &"off");
        if profile.overflow_checks {
            add_codegen(args, "overflow-checks", &"on");
        }
    } else if !profile.overflow_checks {
        add_codegen(args, "overflow-checks", &"off");
    }

    if unit.mode == CompileMode::Test {
        if harness {
            args.push_back("--test".into());
            if profile.panic == "abort" || profile.panic == "immediate-abort" {
                add_args(args, ["-Z", "panic-abort-tests"]);
            }
        } else {
            add_args(args, ["--cfg", "test"]);
        }
    }

    for feature in &unit.features {
        add_args(args, ["--cfg".to_owned(), format!("feature=\"{feature}\"")]);
    }

    if profile.rpath {
        add_codegen(args, "rpath", &"yes");
    }
    if let Some(strip) = profile.strip.named() {
        add_codegen(args, "strip", &strip);
    }
    Ok(())
}

/// Cargo's `check_cfg_args`: the cfgs every package may test, and its
/// declared features.
fn check_cfg_args(args: &mut VecDeque<bytes::Bytes>, meta: &cargo_metadata::Package) {
    let features = meta
        .features
        .keys()
        .map(|feature| format!("\"{feature}\""))
        .collect::<Vec<_>>()
        .join(", ");
    add_args(
        args,
        [
            "--check-cfg".to_owned(),
            "cfg(docsrs,test)".to_owned(),
            "--check-cfg".to_owned(),
            format!("cfg(feature, values({features}))"),
        ],
    );
}

/// The clippy configuration that applies to a local package: the nearest
/// `clippy.toml` or `.clippy.toml` at or above it, as clippy finds it.
fn clippy_config(package_root: &Path) -> Option<PathBuf> {
    package_root.ancestors().find_map(|dir| {
        ["clippy.toml", ".clippy.toml"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
    })
}

/// Whether a unit should emit a separate pipelined `-rmeta` (`-Z no-codegen`)
/// derivation. Gated on `CARGO_DYNDRV_PIPELINE_RMETA=1` and never enabled for
/// `opt-level = 0` builds where frontend time dominates codegen.
fn should_pipeline_rmeta(pipeline_rmeta: bool, unit: &Unit, crate_types: &[&str]) -> bool {
    pipeline_rmeta
        && unit.mode == CompileMode::Build
        && unit.profile.opt_level != "0"
        && crate_types.iter().all(|t| matches!(*t, "lib" | "rlib"))
}

fn parse_rustc_threads(value: Option<&str>) -> eyre::Result<Option<NonZeroUsize>> {
    let Some(raw) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let n: NonZeroUsize = raw
        .parse()
        .wrap_err_with(|| format!("invalid CARGO_DYNDRV_RUSTC_THREADS value `{raw}`"))?;
    Ok(Some(n))
}

fn apply_rustc_threads(
    args: &mut VecDeque<bytes::Bytes>,
    env: &mut BTreeMap<bytes::Bytes, bytes::Bytes>,
    rustc_threads: Option<NonZeroUsize>,
) {
    if let Some(threads) = rustc_threads {
        add_args(args, ["-Z".to_owned(), format!("threads={threads}")]);
        env.insert("RUSTC_BOOTSTRAP".into(), "1".into());
    }
}

fn parse_codegen_backend(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Whether a unit should use the optional `CARGO_DYNDRV_CODEGEN_BACKEND`
/// (e.g. `cranelift`). Proc-macros and build scripts stay on the default LLVM
/// backend for stability, and an explicit profile-level `codegen-backend` is
/// left untouched.
fn should_use_codegen_backend(unit: &Unit, crate_types: &[&str]) -> bool {
    unit.mode != CompileMode::RunCustomBuild
        && !unit.target.for_host()
        && !crate_types.contains(&"proc-macro")
        && unit.profile.codegen_backend.is_none()
}

fn apply_codegen_backend(
    args: &mut VecDeque<bytes::Bytes>,
    env: &mut BTreeMap<bytes::Bytes, bytes::Bytes>,
    unit: &Unit,
    crate_types: &[&str],
    codegen_backend: Option<&str>,
) {
    if let Some(backend) = codegen_backend
        && should_use_codegen_backend(unit, crate_types)
    {
        add_args(
            args,
            ["-Z".to_owned(), format!("codegen-backend={backend}")],
        );
        env.insert("RUSTC_BOOTSTRAP".into(), "1".into());
    }
}

/// Turns a rustc derivation into one that runs clippy over the same crate:
/// clippy-driver takes rustc's arguments, emits only metadata, and adds the
/// clippy arguments.
fn into_clippy_drv(
    mut drv: Derivation,
    tools: &Tools,
    clippy_args: &[String],
    conf_dir: Option<&StorePath>,
    store_dir: &StoreDir,
    user_rustc_bootstrap: Option<&bytes::Bytes>,
) -> eyre::Result<Derivation> {
    let clippy_driver = tools
        .clippy_driver
        .as_ref()
        .ok_or_eyre("clippy needs clippy-driver next to rustc")?;
    let rustc = tools.rustc.real_path.clone_bytes();
    let swap = |arg: &mut bytes::Bytes| {
        if *arg == rustc {
            *arg = clippy_driver.real_path.clone_bytes();
        }
    };
    swap(&mut drv.builder);
    drv.args.iter_mut().for_each(swap);
    drv.inputs
        .insert(SingleDerivedPath::Opaque(clippy_driver.store_path.clone()));

    let mut args = Vec::with_capacity(drv.args.len() + clippy_args.len());
    let mut iter = std::mem::take(&mut drv.args).into_iter();
    while let Some(arg) = iter.next() {
        if arg.starts_with(b"--emit=") {
            args.push("--emit=metadata".into());
        } else if arg.as_ref() == b"-Z" {
            // Strip internal `-Z threads=<N>` and `-Z codegen-backend=<B>`
            // since clippy only emits metadata and strips internal `RUSTC_BOOTSTRAP`.
            if let Some(next) = iter.next() {
                if !next.starts_with(b"threads=") && !next.starts_with(b"codegen-backend=") {
                    args.push(arg);
                    args.push(next);
                }
            } else {
                args.push(arg);
            }
        } else if arg.starts_with(b"-Zthreads=") || arg.starts_with(b"-Zcodegen-backend=") {
            continue;
        } else {
            args.push(arg);
        }
    }
    args.extend(clippy_args.iter().cloned().map(bytes::Bytes::from));
    drv.args = args;
    // Strip our internal `RUSTC_BOOTSTRAP=1` (injected for pipelined `-Z no-codegen`
    // or `-Z threads=<N>`), but preserve any `RUSTC_BOOTSTRAP` explicitly set in
    // the user's environment.
    match user_rustc_bootstrap {
        Some(value) => {
            drv.env.insert("RUSTC_BOOTSTRAP".into(), value.clone());
        }
        None => {
            drv.env.remove(b"RUSTC_BOOTSTRAP".as_slice());
        }
    }

    if let Some(conf_dir) = conf_dir {
        drv.inputs
            .insert(SingleDerivedPath::Opaque(conf_dir.clone()));
        drv.env.insert(
            "CLIPPY_CONF_DIR".into(),
            conf_dir.to_absolute_path(store_dir).into_bytes(),
        );
    }
    drv.name = StorePathName::from_str(&format!("{}-clippy", drv.name))
        .wrap_err("invalid derivation name")?;
    Ok(drv)
}

/// A derivation that depends on `outputs` and lists them: the one output of a
/// test or clippy run.
fn collect_drv(tools: &Tools, name: &str, outputs: &[StorePath]) -> eyre::Result<Derivation> {
    let mut inputs = BTreeSet::from([SingleDerivedPath::Opaque(tools.collect.store_path.clone())]);
    let mut args = vec![
        Placeholder::standard_output(&OUTPUT_OUT)
            .render()
            .into_bytes(),
    ];
    for drv_path in outputs {
        inputs.insert(SingleDerivedPath::Built {
            drv_path: Arc::new(SingleDerivedPath::Opaque(drv_path.clone())),
            output: OUTPUT_OUT.clone(),
        });
        args.push(
            Placeholder::ca_output(drv_path, &OUTPUT_OUT)
                .render()
                .into_bytes(),
        );
    }
    Ok(Derivation {
        name: StorePathName::from_str(name).wrap_err("invalid derivation name")?,
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Text),
        )]),
        inputs,
        platform: PLATFORM.clone(),
        builder: tools.collect.real_path.clone_bytes(),
        args,
        env: BTreeMap::from([
            ("preferLocalBuild".into(), "1".into()),
            ("allowSubstitutes".into(), "".into()),
        ]),
        structured_attrs: None,
    })
}

/// A derivation that runs a compiled test, as `cargo test` runs it, from its
/// package source.
fn test_run_drv(
    tools: &Tools,
    store_dir: &StoreDir,
    unit: &Unit,
    compiled: &UnitCache,
    env: BTreeMap<bytes::Bytes, bytes::Bytes>,
    extern_config: Option<&ExternConfig>,
    test_args: &[String],
) -> eyre::Result<Derivation> {
    let mut exe = Placeholder::ca_output(&compiled.drv_path, &OUTPUT_OUT).render();
    exe.push(&unit.target.name);
    let mut args = vec![
        compiled.src_path.to_absolute_path(store_dir).into_bytes(),
        exe.into_bytes(),
        Placeholder::standard_output(&OUTPUT_OUT)
            .render()
            .into_bytes(),
    ];
    args.extend(test_args.iter().cloned().map(bytes::Bytes::from));
    let mut inputs = BTreeSet::from([
        SingleDerivedPath::Opaque(tools.test_run.store_path.clone()),
        SingleDerivedPath::Opaque(compiled.src_path.clone()),
        SingleDerivedPath::Built {
            drv_path: Arc::new(SingleDerivedPath::Opaque(compiled.drv_path.clone())),
            output: OUTPUT_OUT.clone(),
        },
    ]);
    if let Some(extern_config) = extern_config {
        for extra_input in &extern_config.inputs {
            let store_path = StorePath::from_store_dir_str(store_dir, extra_input)
                .wrap_err("Invalid store path in extra")?;
            inputs.insert(SingleDerivedPath::Opaque(store_path));
        }
    }
    Ok(Derivation {
        name: StorePathName::from_str(&format!("{}-test-run", unit.target.name))
            .wrap_err("invalid derivation name")?,
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
        )]),
        inputs,
        platform: PLATFORM.clone(),
        builder: tools.test_run.real_path.clone_bytes(),
        args,
        env,
        structured_attrs: None,
    })
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    color_eyre::install()?;

    // Someone might want a different one for some reason, idk how to get it
    let store_dir = StoreDir::default();
    let mut store = harmonia_store_remote::DaemonClientBuilder::new()
        .set_store_dir(&store_dir)
        .build_unix(store::daemon_path())
        .await?
        .handshake()
        .await?;

    let tools = tools::Tools::find(&store_dir)?;

    let all_extern_config: BTreeMap<String, ExternConfig> = {
        let extern_path = std::env::var("EXTERN_PATH").unwrap_or("extern.json".to_string());

        if let Ok(content) = std::fs::read_to_string(extern_path) {
            serde_json::from_str(&content).context("Could not parse extern configuration")?
        } else {
            Default::default()
        }
    };

    let sys_args: Vec<_> = std::env::args().collect();
    let (action, cargo_args) = Action::parse(&sys_args[1..])?;

    // Run cargo `--unit-graph`, `cargo metadata`, and rustflags discovery
    // concurrently so we don't pay multiple sequential Cargo startups.
    let (unit_graph, metadata, rustflags) = std::thread::scope(
        |scope| -> eyre::Result<(UnitGraph, cargo_metadata::Metadata, RustFlags)> {
            let cargo_path = &tools.cargo.real_path;
            let rustc_path = &tools.rustc.real_path;

            let unit_graph_handle = scope.spawn(|| UnitGraph::discover(cargo_path, &cargo_args));
            let metadata_handle = scope.spawn(|| {
                let mut command = MetadataCommand::new();
                command.cargo_path(cargo_path.clone());
                if let Some(path) = flag_value(&cargo_args, "--manifest-path") {
                    command.manifest_path(path);
                }
                command.exec().wrap_err("running cargo metadata")
            });
            let rustflags_handle = scope.spawn(|| -> eyre::Result<RustFlags> {
                let cross_target = flag_value(&cargo_args, "--target");
                let target_triple = match cross_target {
                    Some(target) => target.to_owned(),
                    None => host_triple(rustc_path)?,
                };
                RustFlags::discover(cargo_path, &target_triple, cross_target.is_some())
            });

            let unit_graph = unit_graph_handle
                .join()
                .map_err(|_| eyre::eyre!("unit-graph discovery thread panicked"))??;
            let metadata = metadata_handle
                .join()
                .map_err(|_| eyre::eyre!("cargo metadata thread panicked"))??;
            let rustflags = rustflags_handle
                .join()
                .map_err(|_| eyre::eyre!("rustflags discovery thread panicked"))??;
            Ok((unit_graph, metadata, rustflags))
        },
    )?;
    let workspace_members: HashSet<String> = metadata
        .workspace_members
        .iter()
        .map(|id| id.repr.clone())
        .collect();
    let package_metadata: HashMap<_, _> = metadata
        .packages
        .into_iter()
        .map(|package| (package.id.repr.clone(), package))
        .collect();

    let lto = lto::generate(&unit_graph);

    // TODO: improve sorting
    let (ordered_units, transitive_deps) = {
        let mut transitive_deps = HashMap::with_capacity(unit_graph.units.len());
        let mut units = Vec::with_capacity(unit_graph.units.len());
        for root in &unit_graph.roots {
            order_units(&mut transitive_deps, &mut units, &unit_graph.units, *root);
        }
        (units, transitive_deps)
    };

    let pipeline_rmeta = std::env::var("CARGO_DYNDRV_PIPELINE_RMETA").as_deref() == Ok("1");
    let rustc_threads =
        parse_rustc_threads(std::env::var("CARGO_DYNDRV_RUSTC_THREADS").ok().as_deref())?;
    let codegen_backend = parse_codegen_backend(
        std::env::var("CARGO_DYNDRV_CODEGEN_BACKEND")
            .ok()
            .as_deref(),
    );
    let base_env = tools.base_environment();

    // Pre-stage and NAR-encode non-store package sources in parallel across
    // CPU cores while streaming completed NARs into the Nix daemon.
    let package_sources = store::add_package_sources(
        &mut store,
        &store_dir,
        ordered_units.iter().map(|&unit_idx| {
            let unit_meta = &package_metadata[&unit_graph.units[unit_idx].pkg_id];
            let drv_name = clean_drv_name(&unit_meta.name, &unit_meta.version.to_string());
            (unit_meta, format!("{drv_name}-src"))
        }),
    )
    .await?;

    let mut manifests: HashMap<PathBuf, Manifest> = HashMap::new();
    let mut drv_cache: Vec<Option<UnitCache>> = vec![None; unit_graph.units.len()];
    // Compile derivations not yet added to the store, for clippy to derive
    // its own from.
    let mut compile_drvs: HashMap<usize, (Derivation, String)> = HashMap::new();
    // The environment each unit was built with, for running its tests.
    let mut unit_envs: HashMap<usize, BTreeMap<bytes::Bytes, bytes::Bytes>> = HashMap::new();

    for unit_idx in ordered_units {
        let unit = &unit_graph.units[unit_idx];
        let unit_meta = &package_metadata[&unit.pkg_id];
        let manifest_path = unit_meta.manifest_path.as_std_path().to_path_buf();
        if !manifests.contains_key(&manifest_path) {
            manifests.insert(manifest_path.clone(), Manifest::read(&manifest_path)?);
        }
        let manifest = &manifests[&manifest_path];
        let crate_root = unit_meta
            .manifest_path
            .parent()
            .ok_or_eyre("unit does not have a source path")?;

        let drv_name = clean_drv_name(&unit_meta.name, &unit_meta.version.to_string());

        let src_path = package_sources
            .get(&unit.pkg_id)
            .ok_or_eyre("missing pre-staged package source")?
            .clone();

        let mut path: bytes::BytesMut = tools.rustc.path_entry().into();

        let mut env = base_env.clone();
        add_metadata_env(&mut env, unit_meta);

        let manifest_dir = src_path.to_absolute_path(&store_dir);
        env.insert(
            "CARGO_MANIFEST_PATH".into(),
            manifest_dir.join("Cargo.toml").into_bytes(),
        );
        env.insert("CARGO_MANIFEST_DIR".into(), manifest_dir.into_bytes());
        env.insert("CARGO".into(), tools.cargo.real_path.clone_bytes());

        let mut inputs = BTreeSet::from([
            SingleDerivedPath::Opaque(tools.rustc.store_path.clone()),
            SingleDerivedPath::Opaque(tools.cargo.store_path.clone()),
            SingleDerivedPath::Opaque(src_path.clone()),
        ]);

        let unit_rustflags = rustflags.for_unit(unit.platform.as_deref());

        let crate_relative = unit
            .target
            .src_path
            .strip_prefix(crate_root)
            .wrap_err("internal: crate main is not in crate root???")?
            .to_path_buf();

        let direct_dep_hashes: Vec<(&str, &str)> = unit
            .dependencies
            .iter()
            .map(|dep| {
                let cached = drv_cache[dep.index]
                    .as_ref()
                    .ok_or_eyre("units out of order")?;
                Ok((
                    dep.extern_crate_name.as_str(),
                    cached.metadata_hash.as_str(),
                ))
            })
            .collect::<eyre::Result<_>>()?;
        let metadata_hash = metadata_hash::compute(unit, &crate_relative, &direct_dep_hashes);

        let (drv, rmeta_drv, meta) = if unit.mode == CompileMode::RunCustomBuild {
            // running build scripts always get HOST_CC/HOST_CXX, but if the target is local
            // (e.g. a build script for a dependency of a build script) its CC will be HOST_CC,
            // not the target CC
            inputs.insert(SingleDerivedPath::Opaque(tools.host_cc.store_path.clone()));
            inputs.insert(SingleDerivedPath::Opaque(tools.host_cxx.store_path.clone()));
            env.insert("HOST_CC".into(), tools.host_cc.real_path.clone_bytes());
            env.insert("HOST_CXX".into(), tools.host_cxx.real_path.clone_bytes());

            // some build scripts won't work if it can't find the CC in PATH
            path.extend_from_slice(b":");
            path.extend_from_slice(tools.host_cc.path_entry());

            // unit graph uses an empty platform to mean native
            if unit.platform.is_some() {
                inputs.insert(SingleDerivedPath::Opaque(
                    tools.target_cc.store_path.clone(),
                ));
                inputs.insert(SingleDerivedPath::Opaque(
                    tools.target_cxx.store_path.clone(),
                ));
                env.insert("CC".into(), tools.target_cc.real_path.clone_bytes());
                env.insert("CXX".into(), tools.target_cxx.real_path.clone_bytes());
                path.extend_from_slice(b":");
                path.extend_from_slice(tools.target_cc.path_entry());
            } else {
                env.insert("CC".into(), tools.host_cc.real_path.clone_bytes());
                env.insert("CXX".into(), tools.host_cxx.real_path.clone_bytes());
            }

            inputs.insert(SingleDerivedPath::Opaque(
                tools.build_wrap.store_path.clone(),
            ));
            inputs.insert(SingleDerivedPath::Opaque(tools.env_wrap.store_path.clone()));

            let mut args = Vec::new();

            // args that need rustc to calculate (e.g. CARGO_CFG_TARGET_OS, HOST, TARGET)
            {
                let target_env_drv =
                    store::target_env_drv(&mut store, &store_dir, &tools, &unit.platform).await?;
                args.push(
                    Placeholder::ca_output(&target_env_drv, &OUTPUT_OUT)
                        .render()
                        .into_bytes(),
                );
                inputs.insert(SingleDerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(target_env_drv)),
                    output: OUTPUT_OUT.clone(),
                });
            }

            let mut executable_dep = None;
            // cargo gives us a few dependencies.
            // one has the actual built executable, the others are build script
            // executions of dependencies that set metadata
            for dep in &unit.dependencies {
                let dep_cache = drv_cache[dep.index]
                    .as_ref()
                    .ok_or_eyre("units out of order")?;
                let dep_unit = &unit_graph.units[dep.index];
                if dep_unit.mode == CompileMode::Build {
                    executable_dep = Some(dep);
                } else if dep_cache.meta.has_links {
                    inputs.insert(SingleDerivedPath::Built {
                        drv_path: Arc::new(SingleDerivedPath::Opaque(dep_cache.drv_path.clone())),
                        output: OUTPUT_FLAGS.clone(),
                    });
                    let flags = Placeholder::ca_output(&dep_cache.drv_path, &OUTPUT_FLAGS);
                    args.push(flags.render().join(SCRIPT_METADATA_ENV).into_bytes());
                }
            }

            let Some(executable_dep) = executable_dep else {
                eyre::bail!("build script execution did not specify what to run");
            };

            let executable_cache = drv_cache[executable_dep.index]
                .as_ref()
                .ok_or_eyre("units out of order")?;
            inputs.insert(SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(executable_cache.drv_path.clone())),
                output: OUTPUT_OUT.clone(),
            });

            // terminate env-wrap args
            args.push("--".into());
            // build-wrap executable (running inside env-wrap)
            args.push(tools.build_wrap.real_path.clone_bytes());
            // cwd (directory for build.rs exeuction)
            args.push(src_path.to_absolute_path(&store_dir).into_bytes());
            // links_key
            args.push(unit_meta.links.clone().unwrap_or_default().into());
            // bin_targets: pre-create empty per-bin link-arg files for all bin
            // targets in this package so `@args-link-bin/<name>` always exists.
            let bin_targets: BTreeSet<&str> = unit_meta
                .targets
                .iter()
                .filter(|t| t.is_bin())
                .map(|t| t.name.as_str())
                .collect();
            args.push(bin_targets.into_iter().collect::<Vec<_>>().join(",").into());
            // flags_dir
            args.push(Placeholder::standard_output(&OUTPUT_FLAGS).into_bytes());
            // out_dir
            args.push(Placeholder::standard_output(&OUTPUT_OUT).into_bytes());
            // script
            args.push({
                let mut script =
                    Placeholder::ca_output(&executable_cache.drv_path, &OUTPUT_OUT).render();
                script.push(&executable_dep.extern_crate_name);
                script.into_bytes()
            });

            // Determinism for floating-CA build script outputs (cc/ar timestamps).
            env.insert("SOURCE_DATE_EPOCH".into(), "1".into());
            env.insert("ZERO_AR_DATE".into(), "1".into());

            if let Some(extern_config) = all_extern_config.get(&unit.pkg_id) {
                eprintln!("Handling external config for {}", unit.pkg_id);
                apply_extern_env_and_inputs(
                    extern_config,
                    &store_dir,
                    &mut inputs,
                    &mut env,
                    &mut path,
                )?;
            }

            // What cargo's `build_work` (`src/compiler/custom_build.rs`)
            // sets for a build script, beyond what target-env reports.
            for feature in &unit.features {
                env.insert(
                    format!("CARGO_FEATURE_{}", envify(feature)).into(),
                    "1".into(),
                );
            }
            env.insert("CARGO_CFG_FEATURE".into(), unit.features.join(",").into());
            if unit.profile.debug_assertions {
                env.insert("CARGO_CFG_DEBUG_ASSERTIONS".into(), "".into());
            }
            env.insert("OPT_LEVEL".into(), unit.profile.opt_level.clone().into());
            env.insert(
                "DEBUG".into(),
                unit.profile.debuginfo.is_on().to_string().into(),
            );
            // Cargo names the profile's root, which the unit graph does not
            // give. Profiles that inherit from release are named here by
            // their own name and read as debug.
            let profile_root = match unit.profile.name.as_str() {
                "release" | "bench" => "release",
                _ => "debug",
            };
            env.insert("PROFILE".into(), profile_root.into());
            if let Some(rustdoc) = &tools.rustdoc {
                env.insert("RUSTDOC".into(), rustdoc.real_path.clone_bytes());
            }
            env.insert(
                "CARGO_ENCODED_RUSTFLAGS".into(),
                unit_rustflags.join("\x1f").into(),
            );
            if let Some(links) = &unit_meta.links {
                env.insert("CARGO_MANIFEST_LINKS".into(), links.clone().into());
            }
            env.insert("CARGO_TRIM_PATHS_SCOPE".into(), "none".into());
            env.insert("CARGO_TRIM_PATHS_REMAP".into(), "".into());
            env.insert("PATH".into(), path.into());
            (
                Derivation {
                    name: StorePathName::from_str(&format!("{}-run", drv_name))
                        .wrap_err("invalid derivation name")?,
                    outputs: BTreeMap::from([
                        (
                            OUTPUT_OUT.clone(),
                            DerivationOutput::CAFloating(
                                ContentAddressMethodAlgorithm::NixArchive(SHA256),
                            ),
                        ),
                        (
                            OUTPUT_FLAGS.clone(),
                            DerivationOutput::CAFloating(
                                ContentAddressMethodAlgorithm::NixArchive(SHA256),
                            ),
                        ),
                    ]),
                    inputs,
                    platform: PLATFORM.clone(),
                    builder: tools.env_wrap.real_path.clone_bytes(),
                    args,
                    env,
                    structured_attrs: None,
                },
                None,
                UnitCacheMeta {
                    custom_output: true,
                    has_links: unit_meta.links.is_some(),
                    ..Default::default()
                },
            )
        } else {
            let crate_types = unit.crate_types();
            if crate_types.is_empty() {
                eyre::bail!(
                    "unit {} has unexpected crate types, {:?}",
                    unit.pkg_id,
                    unit.target.crate_types
                );
            }
            let local = is_local(unit_meta);
            let has_rlib = crate_types.iter().any(|t| matches!(*t, "lib" | "rlib"));
            let is_pipelined_lib = should_pipeline_rmeta(pipeline_rmeta, unit, &crate_types);
            // Linking needs the dependencies' full rlibs; pure libraries pipeline
            // against upstream metadata-only derivations.
            let needs_rlib = unit.is_executable()
                || crate_types
                    .iter()
                    .any(|t| matches!(*t, "proc-macro" | "dylib" | "cdylib" | "staticlib"));

            // nix derivation args start at argv[1], but we put rustc in here anyway.
            // It's easier to add the wrapper if needed
            let mut args = VecDeque::from([tools.rustc.real_path.clone_bytes()]);
            // rustc handles finding other source files for us
            {
                let mut path = src_path.to_absolute_path(&store_dir);
                path.push(&crate_relative);
                args.push_back(path.into_bytes())
            }

            let crate_name = unit.target.crate_name();
            add_long(&mut args, "crate-name", &crate_name);
            add_long(&mut args, "edition", &unit.target.edition);
            // A test's crate type is decided by --test. Otherwise pass every
            // crate type the target declares, in one compile as cargo does.
            if unit.mode != CompileMode::Test {
                for crate_type in &crate_types {
                    add_long(&mut args, "crate-type", crate_type);
                }
            }

            // What cargo's `fill_rustc_tool_env` and `prepare_rustc` add.
            env.insert("CARGO_CRATE_NAME".into(), crate_name.clone().into());
            if unit.target.kind.iter().any(|kind| kind == "bin") {
                env.insert("CARGO_BIN_NAME".into(), unit.target.name.clone().into());
            }
            if workspace_members.contains(&unit.pkg_id) {
                env.insert("CARGO_PRIMARY_PACKAGE".into(), "1".into());
            }
            if unit
                .target
                .kind
                .iter()
                .any(|kind| kind == "test" || kind == "bench")
            {
                env.insert("CARGO_TARGET_TMPDIR".into(), TARGET_TMPDIR.into());
            }

            // An executable is named after its target, as cargo installs it.
            // A build script keeps rustc's name, which its runner looks up.
            // `--emit=link=<path>` names the file and, unlike `-o`, leaves
            // `--out-dir` in force, which is what creates the output directory.
            let named_executable = unit.is_executable() && !unit.target.is_custom_build();
            let out_dir = Placeholder::standard_output(&OUTPUT_OUT).render();
            add_long(&mut args, "out-dir", &out_dir.display());
            if unit.mode == CompileMode::Check {
                add_long(&mut args, "emit", &"metadata");
            } else if unit.mode == CompileMode::Build && has_rlib {
                add_long(&mut args, "emit", &"metadata,link");
            } else if named_executable {
                let executable = out_dir.join(&unit.target.name);
                add_long(
                    &mut args,
                    "emit",
                    &format_args!("link={}", executable.display()),
                );
            } else {
                add_long(&mut args, "emit", &"link");
            }

            profile_args(
                &mut args,
                unit,
                lto[unit_idx],
                manifest.harness(&unit.target),
            )?;
            check_cfg_args(&mut args, unit_meta);

            // Remap the Nix store source path to `<pkg>-<ver>` so CA outputs do
            // not embed raw `/nix/store/...-src` paths or retain source refs.
            let remap_prefix = format!(
                "{}={}",
                src_path.to_absolute_path(&store_dir).display(),
                drv_name
            );
            add_long(&mut args, "remap-path-prefix", &remap_prefix);

            // Dependencies are not ours to lint, and a `#![deny(warnings)]` in
            // one must not fail the build when rustc grows a lint.
            if local {
                add_args(&mut args, manifest.lint_rustflags()?);
            } else {
                add_long(&mut args, "cap-lints", &"allow");
            }

            // Notice that there is metadata but no extra-filename.
            // Since every crate goes in its own derivation with its own output directory,
            // there is no chance filenames will ever conflict.
            // Symbol names, on the other hand, are linked into the same binary,
            // so metadata is required to prevent linking conflicts.
            add_codegen(&mut args, "metadata", &metadata_hash);
            let base_name = if unit.mode != CompileMode::Test
                && crate_types
                    .iter()
                    .any(|t| matches!(*t, "lib" | "rlib" | "dylib" | "proc-macro"))
            {
                // cargo uses rustc outputs to learn rmeta locations.
                // we don't have that luxury, but the default path is documented.
                Some(format!("lib{}", crate_name))
            } else {
                None
            };

            for transitive_dep in &transitive_deps[&unit_idx] {
                let dep = drv_cache[*transitive_dep]
                    .as_ref()
                    .ok_or_eyre("units out of order")?;
                let dep_drv = dep.dep_drv_path(needs_rlib);
                // Needed for either library deps or OUT_PATH
                inputs.insert(SingleDerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(dep_drv.clone())),
                    output: OUTPUT_OUT.clone(),
                });

                if dep.meta.custom_output {
                    inputs.insert(SingleDerivedPath::Built {
                        drv_path: Arc::new(SingleDerivedPath::Opaque(dep_drv.clone())),
                        output: OUTPUT_FLAGS.clone(),
                    });

                    let flags = Placeholder::ca_output(dep_drv, &OUTPUT_FLAGS).render();

                    args.push_back(
                        format!("@{}", flags.join(SCRIPT_TRANSITIVE_ARGS).display()).into(),
                    );
                } else {
                    let placeholder = Placeholder::ca_output(dep_drv, &OUTPUT_OUT).render();
                    args.push_back("-L".into());
                    args.push_back(format!("dependency={}", placeholder.display()).into());
                }
            }

            for direct_dep in &unit.dependencies {
                // no need to add inputs here, they're already handled from transitive deps
                let dep = drv_cache[direct_dep.index]
                    .as_ref()
                    .ok_or_eyre("units out of order")?;
                let dep_unit = &unit_graph.units[direct_dep.index];
                let dep_drv = dep.dep_drv_path(needs_rlib);

                let out = Placeholder::ca_output(dep_drv, &OUTPUT_OUT).render();

                if let Some(dep_base_name) = dep.meta.base_name.as_ref() {
                    args.push_back("--extern".into());
                    args.push_back(
                        extern_declaration(
                            needs_rlib,
                            &direct_dep.extern_crate_name,
                            &out,
                            dep_base_name,
                            dep_unit,
                        )?
                        .into(),
                    );
                }
                // An integration test finds its package's binaries through
                // `CARGO_BIN_EXE_<name>`, which cargo sets at compile time.
                if dep_unit.mode == CompileMode::Build
                    && dep_unit.target.kind.iter().any(|kind| kind == "bin")
                    && dep_unit.pkg_id == unit.pkg_id
                {
                    let mut exe = out.clone();
                    exe.push(&dep_unit.target.name);
                    env.insert(
                        format!("CARGO_BIN_EXE_{}", dep_unit.target.name).into(),
                        exe.into_bytes(),
                    );
                }
                if dep.meta.custom_output {
                    inputs.insert(SingleDerivedPath::Opaque(tools.env_wrap.store_path.clone()));
                    env.insert("OUT_DIR".into(), out.into_bytes());
                    let flags = Placeholder::ca_output(dep_drv, &OUTPUT_FLAGS).render();

                    // reversed since we're pushing from the front
                    args.push_front("--".into());
                    args.push_front(flags.join(SCRIPT_IMMEDIATE_ENV).into_bytes());
                    args.push_front(tools.env_wrap.real_path.clone_bytes());

                    args.push_back(
                        format!("@{}", flags.join(SCRIPT_IMMEDIATE_ARGS).display()).into(),
                    );
                    for scoped_arg_file in scoped_link_arg_files(unit, &crate_types, &flags) {
                        args.push_back(format!("@{}", scoped_arg_file.display()).into());
                    }
                }
            }

            if let Some(ref target) = unit.platform {
                add_long(&mut args, "target", target);
            }

            {
                // rustc doesn't respect CC environment variable
                // unix-like platforms use cc as linker
                // this won't work for wasm, though.
                let cc = if unit.platform.is_some() {
                    &tools.target_cc
                } else {
                    &tools.host_cc
                };

                inputs.insert(SingleDerivedPath::Opaque(cc.store_path.clone()));
                add_codegen(&mut args, "linker", &cc.real_path.display());

                let links_native = unit.is_executable()
                    || crate_types
                        .iter()
                        .any(|t| matches!(*t, "proc-macro" | "dylib" | "cdylib"));
                let can_use_linker = unit.platform.is_some()
                    || tools.host_cc.store_path == tools.target_cc.store_path;
                if links_native
                    && can_use_linker
                    && let Some(linker) = &tools.linker
                {
                    inputs.insert(SingleDerivedPath::Opaque(linker.store_path.clone()));
                    add_args(&mut args, tools::linker_args(linker)?);
                }
            }
            // internal to rustc, but required
            if crate_types.contains(&"proc-macro") {
                args.push_back("--extern".into());
                args.push_back("proc_macro".into());
            }

            if let Some(extern_config) = all_extern_config.get(&unit.pkg_id) {
                apply_extern_env_and_inputs(
                    extern_config,
                    &store_dir,
                    &mut inputs,
                    &mut env,
                    &mut path,
                )?;
                add_args(&mut args, extern_config.rustc_flags.iter().cloned());
            }

            if needs_rlib {
                let mut seen_extern_pkgs = HashSet::new();
                for transitive_dep in &transitive_deps[&unit_idx] {
                    let dep_pkg_id = &unit_graph.units[*transitive_dep].pkg_id;
                    if !seen_extern_pkgs.insert(dep_pkg_id) {
                        continue;
                    }
                    if let Some(dep_extern) = all_extern_config.get(dep_pkg_id) {
                        let link_flags = extract_link_flags(&dep_extern.rustc_flags);
                        if !link_flags.is_empty() {
                            for extra_input in &dep_extern.inputs {
                                let store_path =
                                    StorePath::from_store_dir_str(&store_dir, extra_input)
                                        .wrap_err("Invalid store path in extra")?;
                                inputs.insert(SingleDerivedPath::Opaque(store_path));
                            }
                            add_args(&mut args, link_flags);
                        }
                    }
                }
            }

            // RUSTFLAGS and configuration come last, as cargo appends them.
            add_args(&mut args, unit_rustflags.iter().cloned());

            // Parallel rustc frontend (`-Z threads=<N>`) when requested.
            apply_rustc_threads(&mut args, &mut env, rustc_threads);

            // Optional codegen backend (`-Z codegen-backend=<backend>`) for
            // non-proc-macro, non-build-script crates.
            apply_codegen_backend(
                &mut args,
                &mut env,
                unit,
                &crate_types,
                codegen_backend.as_deref(),
            );

            // Both pipelined `rmeta` (`-Z no-codegen`) and `rlib` derivations
            // set `RUSTC_BOOTSTRAP=1` so rustc produces identical crate SVHs.
            if is_pipelined_lib {
                env.insert("RUSTC_BOOTSTRAP".into(), "1".into());
            }

            env.insert("PATH".into(), path.into());
            let builder = args.pop_front().ok_or_eyre("empty rustc command line")?;
            let drv = Derivation {
                name: StorePathName::from_str(&drv_name).wrap_err("invalid derivation name")?,
                outputs: BTreeMap::from([(
                    OUTPUT_OUT.clone(),
                    DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
                )]),
                inputs,
                platform: PLATFORM.clone(),
                builder,
                args: args.into(),
                env,
                structured_attrs: None,
            };
            let rmeta_drv = if is_pipelined_lib {
                let mut rmeta = drv.clone();
                rmeta.name = StorePathName::from_str(&format!("{drv_name}-rmeta"))
                    .wrap_err("invalid derivation name")?;
                rmeta.args.push("-Z".into());
                rmeta.args.push("no-codegen".into());
                Some(rmeta)
            } else {
                None
            };
            (
                drv,
                rmeta_drv,
                UnitCacheMeta {
                    base_name,
                    ..Default::default()
                },
            )
        };

        if matches!(action, Action::Clippy { .. }) {
            compile_drvs.insert(unit_idx, (drv.clone(), drv_name.clone()));
        }
        unit_envs.insert(unit_idx, drv.env.clone());
        let drv_kind = if is_local(unit_meta) {
            DrvKind::Local
        } else {
            DrvKind::Dependency
        };
        let rmeta_drv_path = match rmeta_drv {
            Some(rmeta) => Some(
                store::add_drv_to_store(
                    &mut store,
                    &store_dir,
                    rmeta,
                    &format!("{drv_name}-rmeta"),
                    drv_kind,
                )
                .await?,
            ),
            None => None,
        };
        let drv_path =
            store::add_drv_to_store(&mut store, &store_dir, drv, &drv_name, drv_kind).await?;
        drv_cache[unit_idx] = Some(UnitCache {
            drv_path,
            rmeta_drv_path,
            metadata_hash,
            meta,
            src_path,
        });
    }

    let cached = |idx: usize| drv_cache[idx].as_ref().ok_or_eyre("unit was not generated");

    // The derivations each output stands for, by output name.
    let mut results: Vec<(String, StorePath)> = Vec::new();
    match &action {
        Action::Build => {
            for &unit_idx in &unit_graph.roots {
                let name = unit_graph.units[unit_idx].target.name.clone();
                if results.iter().any(|(existing, _)| *existing == name) {
                    eyre::bail!("two root units are both named {name}");
                }
                results.push((name, cached(unit_idx)?.drv_path.clone()));
            }
        }
        Action::Test { test_args } => {
            let mut runs = Vec::new();
            for (unit_idx, unit) in unit_graph.units.iter().enumerate() {
                if unit.mode != CompileMode::Test {
                    continue;
                }
                let compiled = cached(unit_idx)?;
                let mut env = unit_envs.remove(&unit_idx).unwrap_or_default();
                // Compile-time paths into other derivations, which the run
                // neither has nor reads: OUT_DIR and CARGO_BIN_EXE_* are
                // compiled in through env!.
                env.retain(|key, _| {
                    key.as_ref() != b"OUT_DIR" && !key.starts_with(b"CARGO_BIN_EXE_")
                });
                let drv = test_run_drv(
                    &tools,
                    &store_dir,
                    unit,
                    compiled,
                    env,
                    all_extern_config.get(&unit.pkg_id),
                    test_args,
                )?;
                let name = format!("{}-test-run", unit.target.name);
                let test_kind = if is_local(&package_metadata[&unit.pkg_id]) {
                    DrvKind::Local
                } else {
                    DrvKind::Dependency
                };
                runs.push(
                    store::add_drv_to_store(&mut store, &store_dir, drv, &name, test_kind).await?,
                );
            }
            let drv = collect_drv(&tools, "test", &runs)?;
            results.push((
                "test".to_owned(),
                store::add_drv_to_store(&mut store, &store_dir, drv, "test", DrvKind::Trivial)
                    .await?,
            ));
        }
        Action::Clippy { clippy_args } => {
            let mut config_dirs: HashMap<PathBuf, StorePath> = HashMap::new();
            let mut lints = Vec::new();
            for (unit_idx, unit) in unit_graph.units.iter().enumerate() {
                let unit_meta = &package_metadata[&unit.pkg_id];
                if !is_local(unit_meta)
                    || !matches!(unit.mode, CompileMode::Build | CompileMode::Test)
                {
                    continue;
                }
                let Some((drv, drv_name)) = compile_drvs.remove(&unit_idx) else {
                    continue;
                };
                let package_root = unit_meta
                    .manifest_path
                    .parent()
                    .ok_or_eyre("manifest has no parent directory")?;
                let conf_dir = match clippy_config(package_root.as_std_path()) {
                    Some(file) => {
                        let dir = file.parent().ok_or_eyre("config has no directory")?;
                        if !config_dirs.contains_key(dir) {
                            let staged = tempfile::tempdir()?;
                            let name = file.file_name().ok_or_eyre("config has no name")?;
                            std::fs::copy(&file, staged.path().join(name))?;
                            let stored =
                                store::add_dir_to_store(&mut store, staged.path(), "clippy-conf")
                                    .await?;
                            config_dirs.insert(dir.to_path_buf(), stored);
                        }
                        config_dirs.get(dir)
                    }
                    None => None,
                };
                let drv = into_clippy_drv(
                    drv,
                    &tools,
                    clippy_args,
                    conf_dir,
                    &store_dir,
                    base_env.get(b"RUSTC_BOOTSTRAP".as_slice()),
                )?;
                let name = format!("{drv_name}-{}-clippy", unit.target.name);
                lints.push(
                    store::add_drv_to_store(&mut store, &store_dir, drv, &name, DrvKind::Local)
                        .await?,
                );
            }
            let drv = collect_drv(&tools, "clippy", &lints)?;
            results.push((
                "clippy".to_owned(),
                store::add_drv_to_store(&mut store, &store_dir, drv, "clippy", DrvKind::Trivial)
                    .await?,
            ));
        }
    }

    for (name, drv_path) in &results {
        println!("{}", store_dir.display(drv_path));
        if store::is_in_derivation() {
            store::submit_wrapper(&mut store, &store_dir, &tools.ln, name, drv_path).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn clippy_reads_the_build_graph_and_test_the_test_graph() -> eyre::Result<()> {
        let (action, cargo) =
            Action::parse(&strings(&["clippy", "--release", "--", "-D", "warnings"]))?;
        assert!(
            matches!(&action, Action::Clippy { clippy_args } if *clippy_args == ["-D", "warnings"])
        );
        assert_eq!(cargo, ["build", "--all-targets", "--release"]);

        let (_, cargo) = Action::parse(&strings(&["clippy", "--lib"]))?;
        assert_eq!(cargo, ["build", "--lib"]);

        let (action, cargo) = Action::parse(&strings(&["test", "--no-run", "-p", "a"]))?;
        assert!(matches!(&action, Action::Test { test_args } if test_args.is_empty()));
        assert_eq!(cargo, ["test", "--no-run", "-p", "a"]);
        Ok(())
    }

    #[test]
    fn build_passes_cargo_arguments_through() -> eyre::Result<()> {
        let args = strings(&["build", "--target", "x86_64-unknown-linux-gnu"]);
        let (action, cargo) = Action::parse(&args)?;
        assert!(matches!(action, Action::Build));
        assert_eq!(cargo, args);
        assert_eq!(
            flag_value(&cargo, "--target"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            flag_value(&strings(&["--target=wasm32-wasip1"]), "--target"),
            Some("wasm32-wasip1")
        );
        assert!(Action::parse(&strings(&["doc"])).is_err());
        Ok(())
    }

    #[test]
    fn clean_drv_name_uses_pkg_ver_and_sanitizes() {
        assert_eq!(clean_drv_name("serde", "1.0.229"), "serde-1.0.229");
        assert_eq!(
            clean_drv_name("my_crate", "0.1.0-alpha.1+build.2"),
            "my_crate-0.1.0-alpha.1+build.2"
        );
        assert_eq!(clean_drv_name(".weird", "1.0.0"), "_weird-1.0.0");
        assert_eq!(clean_drv_name("bad/name:1", "0.2.0"), "bad-name-1-0.2.0");
    }

    #[test]
    fn extern_config_deserializes_rustc_flags() -> eyre::Result<()> {
        let json = r#"{
            "inputs": ["/nix/store/00000000000000000000000000000000-mesa-24.0"],
            "rustcFlags": ["-L", "native=/nix/store/00000000000000000000000000000000-mesa-24.0/lib"]
        }"#;
        let cfg: ExternConfig = serde_json::from_str(json)?;
        assert_eq!(cfg.inputs.len(), 1);
        assert_eq!(
            cfg.rustc_flags,
            [
                "-L",
                "native=/nix/store/00000000000000000000000000000000-mesa-24.0/lib"
            ]
        );
        Ok(())
    }

    #[test]
    fn extract_link_flags_filters_to_linker_flags() {
        let flags = strings(&[
            "-L",
            "native=/nix/store/aaa/lib",
            "--cfg",
            "custom",
            "-Lnative=/nix/store/bbb/lib",
            "-l",
            "xkbcommon",
            "-lgbm",
            "-C",
            "link-arg=-Wl,-rpath,/foo",
            "-C",
            "opt-level=3",
            "-Clink-args=-Wl,--as-needed",
            "-A",
            "warnings",
        ]);
        assert_eq!(
            extract_link_flags(&flags),
            [
                "-L",
                "native=/nix/store/aaa/lib",
                "-Lnative=/nix/store/bbb/lib",
                "-l",
                "xkbcommon",
                "-lgbm",
                "-C",
                "link-arg=-Wl,-rpath,/foo",
                "-Clink-args=-Wl,--as-needed",
            ]
        );
    }

    fn make_unit(kind: &[&str], crate_types: &[&str], name: &str, mode: CompileMode) -> Unit {
        Unit {
            pkg_id: "path+file:///repo#pkg@0.1.0".to_owned(),
            target: unit_graph::Target {
                kind: strings(kind),
                crate_types: strings(crate_types),
                name: name.to_owned(),
                src_path: PathBuf::from("/repo/src/lib.rs"),
                edition: "2024".to_owned(),
            },
            profile: unit_graph::Profile {
                name: "dev".to_owned(),
                opt_level: "0".to_owned(),
                lto: "false".to_owned(),
                codegen_backend: None,
                codegen_units: None,
                debuginfo: unit_graph::DebugInfo::Level(0),
                split_debuginfo: None,
                debug_assertions: true,
                overflow_checks: true,
                rpath: false,
                incremental: false,
                panic: "unwind".to_owned(),
                strip: unit_graph::Strip::Resolved(unit_graph::StripInner::None),
                rustflags: Vec::new(),
                trim_paths: unit_graph::TrimPaths::default(),
            },
            platform: None,
            mode,
            features: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn extern_declaration_handles_multi_crate_type_libraries() -> eyre::Result<()> {
        let out = Path::new("/nix/store/aaa-foo");

        let cdylib_rlib = make_unit(
            &["cdylib", "rlib"],
            &["cdylib", "rlib"],
            "foo",
            CompileMode::Build,
        );
        assert_eq!(
            extern_declaration(true, "foo", out, "libfoo", &cdylib_rlib)?,
            "foo=/nix/store/aaa-foo/libfoo.rlib"
        );
        assert_eq!(
            extern_declaration(false, "foo", out, "libfoo", &cdylib_rlib)?,
            "foo=/nix/store/aaa-foo/libfoo.rmeta"
        );

        let staticlib_rlib = make_unit(
            &["staticlib", "rlib"],
            &["staticlib", "rlib"],
            "bar",
            CompileMode::Build,
        );
        assert_eq!(
            extern_declaration(true, "bar", out, "libbar", &staticlib_rlib)?,
            "bar=/nix/store/aaa-foo/libbar.rlib"
        );

        let proc_macro = make_unit(&["proc-macro"], &["proc-macro"], "pm", CompileMode::Build);
        assert_eq!(
            extern_declaration(true, "pm", out, "libpm", &proc_macro)?,
            "pm=/nix/store/aaa-foo/libpm.so"
        );
        Ok(())
    }

    #[test]
    fn scoped_link_arg_files_match_target_kind_and_mode() {
        let flags = Path::new("/flags");

        let bin = make_unit(&["bin"], &["bin"], "my-app", CompileMode::Build);
        assert_eq!(
            scoped_link_arg_files(&bin, &bin.crate_types(), flags),
            [
                PathBuf::from("/flags/args-link-bins"),
                PathBuf::from("/flags/args-link-bin/my-app"),
            ]
        );

        let unit_test = make_unit(&["bin"], &["bin"], "my-app", CompileMode::Test);
        assert_eq!(
            scoped_link_arg_files(&unit_test, &unit_test.crate_types(), flags),
            [PathBuf::from("/flags/args-link-tests")]
        );

        let integ_test = make_unit(&["test"], &["bin"], "it", CompileMode::Test);
        assert_eq!(
            scoped_link_arg_files(&integ_test, &integ_test.crate_types(), flags),
            [PathBuf::from("/flags/args-link-tests")]
        );

        let example = make_unit(&["example"], &["bin"], "demo", CompileMode::Build);
        assert_eq!(
            scoped_link_arg_files(&example, &example.crate_types(), flags),
            [PathBuf::from("/flags/args-link-examples")]
        );

        let cdylib_rlib = make_unit(
            &["cdylib", "rlib"],
            &["cdylib", "rlib"],
            "capi",
            CompileMode::Build,
        );
        assert_eq!(
            scoped_link_arg_files(&cdylib_rlib, &cdylib_rlib.crate_types(), flags),
            [PathBuf::from("/flags/args-link-cdylib")]
        );

        let rlib = make_unit(&["rlib"], &["rlib"], "pure", CompileMode::Build);
        assert!(scoped_link_arg_files(&rlib, &rlib.crate_types(), flags).is_empty());
    }

    #[test]
    fn into_clippy_drv_adds_clippy_input_and_strips_bootstrap() -> eyre::Result<()> {
        let store_dir = StoreDir::default();
        let make_tool = |sp: &str, rel: &str| -> eyre::Result<tools::Tool> {
            let store_path = StorePath::from_str(sp)?;
            let real_path = store_path.to_absolute_path(&store_dir).join(rel);
            Ok(tools::Tool {
                store_path,
                real_path,
            })
        };
        let rustc = make_tool("00000000000000000000000000000001-rustc-1.97.1", "bin/rustc")?;
        let clippy = make_tool(
            "00000000000000000000000000000002-clippy-1.97.1",
            "bin/clippy-driver",
        )?;
        let dummy = make_tool("00000000000000000000000000000003-dummy", "bin/dummy")?;
        let tools = Tools {
            rustc: rustc.clone(),
            clippy_driver: Some(clippy.clone()),
            rustdoc: None,
            cargo: dummy.clone(),
            target_cc: dummy.clone(),
            host_cc: dummy.clone(),
            target_cxx: dummy.clone(),
            host_cxx: dummy.clone(),
            linker: None,
            env_wrap: dummy.clone(),
            build_wrap: dummy.clone(),
            target_env: dummy.clone(),
            test_run: dummy.clone(),
            collect: dummy.clone(),
            ln: dummy,
        };
        let drv = Derivation {
            name: StorePathName::from_str("demo-0.1.0")?,
            outputs: BTreeMap::from([(
                OUTPUT_OUT.clone(),
                DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
            )]),
            inputs: BTreeSet::from([SingleDerivedPath::Opaque(rustc.store_path.clone())]),
            platform: PLATFORM.clone(),
            builder: rustc.real_path.clone_bytes(),
            args: vec!["--emit=metadata,link".into(), "--crate-name=demo".into()],
            env: BTreeMap::from([("RUSTC_BOOTSTRAP".into(), "1".into())]),
            structured_attrs: None,
        };

        let clippy_drv = into_clippy_drv(
            drv,
            &tools,
            &strings(&["-D", "warnings"]),
            None,
            &store_dir,
            None,
        )?;

        assert_eq!(clippy_drv.builder, clippy.real_path.clone_bytes());
        assert!(
            clippy_drv
                .inputs
                .contains(&SingleDerivedPath::Opaque(clippy.store_path))
        );
        assert!(!clippy_drv.env.contains_key(b"RUSTC_BOOTSTRAP".as_slice()));
        assert_eq!(
            clippy_drv.args,
            vec![
                bytes::Bytes::from("--emit=metadata"),
                bytes::Bytes::from("--crate-name=demo"),
                bytes::Bytes::from("-D"),
                bytes::Bytes::from("warnings"),
            ]
        );
        assert_eq!(clippy_drv.name.as_ref(), "demo-0.1.0-clippy");
        Ok(())
    }

    #[test]
    fn should_pipeline_rmeta_gates_on_flag_and_opt_level() {
        let mut rlib_dev = make_unit(&["lib"], &["lib"], "foo", CompileMode::Build);
        let mut rlib_rel = make_unit(&["lib"], &["lib"], "foo", CompileMode::Build);
        rlib_rel.profile.opt_level = "2".to_owned();
        let mut bin_rel = make_unit(&["bin"], &["bin"], "app", CompileMode::Build);
        bin_rel.profile.opt_level = "2".to_owned();

        // Disabled by default (pipeline_rmeta = false).
        assert!(!should_pipeline_rmeta(
            false,
            &rlib_rel,
            &rlib_rel.crate_types()
        ));
        // Never enabled for opt-level = "0" even when pipeline_rmeta = true.
        assert!(!should_pipeline_rmeta(
            true,
            &rlib_dev,
            &rlib_dev.crate_types()
        ));
        // Enabled for pure lib/rlib with opt-level != "0" when pipeline_rmeta = true.
        assert!(should_pipeline_rmeta(
            true,
            &rlib_rel,
            &rlib_rel.crate_types()
        ));
        // Never enabled for binaries.
        assert!(!should_pipeline_rmeta(
            true,
            &bin_rel,
            &bin_rel.crate_types()
        ));
        // Never enabled for test mode.
        rlib_dev.mode = CompileMode::Test;
        rlib_dev.profile.opt_level = "2".to_owned();
        assert!(!should_pipeline_rmeta(
            true,
            &rlib_dev,
            &rlib_dev.crate_types()
        ));
    }

    #[test]
    fn rustc_threads_adds_z_threads_and_bootstrap_and_clippy_strips_both() -> eyre::Result<()> {
        assert_eq!(parse_rustc_threads(None)?, None);
        assert_eq!(parse_rustc_threads(Some(""))?, None);
        assert_eq!(parse_rustc_threads(Some("  "))?, None);
        assert!(parse_rustc_threads(Some("0")).is_err());
        assert!(parse_rustc_threads(Some("abc")).is_err());
        let threads = parse_rustc_threads(Some("8"))?;
        assert_eq!(threads.map(NonZeroUsize::get), Some(8));

        let mut args = VecDeque::from([
            bytes::Bytes::from("--emit=metadata,link"),
            bytes::Bytes::from("--crate-name=demo"),
        ]);
        let mut env = BTreeMap::new();
        apply_rustc_threads(&mut args, &mut env, threads);
        assert_eq!(
            args,
            VecDeque::from([
                bytes::Bytes::from("--emit=metadata,link"),
                bytes::Bytes::from("--crate-name=demo"),
                bytes::Bytes::from("-Z"),
                bytes::Bytes::from("threads=8"),
            ])
        );
        assert_eq!(
            env.get(b"RUSTC_BOOTSTRAP".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );

        let store_dir = StoreDir::default();
        let make_tool = |sp: &str, rel: &str| -> eyre::Result<tools::Tool> {
            let store_path = StorePath::from_str(sp)?;
            let real_path = store_path.to_absolute_path(&store_dir).join(rel);
            Ok(tools::Tool {
                store_path,
                real_path,
            })
        };
        let rustc = make_tool("00000000000000000000000000000001-rustc-1.97.1", "bin/rustc")?;
        let clippy = make_tool(
            "00000000000000000000000000000002-clippy-1.97.1",
            "bin/clippy-driver",
        )?;
        let dummy = make_tool("00000000000000000000000000000003-dummy", "bin/dummy")?;
        let tools = Tools {
            rustc: rustc.clone(),
            clippy_driver: Some(clippy),
            rustdoc: None,
            cargo: dummy.clone(),
            target_cc: dummy.clone(),
            host_cc: dummy.clone(),
            target_cxx: dummy.clone(),
            host_cxx: dummy.clone(),
            linker: None,
            env_wrap: dummy.clone(),
            build_wrap: dummy.clone(),
            target_env: dummy.clone(),
            test_run: dummy.clone(),
            collect: dummy.clone(),
            ln: dummy,
        };
        let drv = Derivation {
            name: StorePathName::from_str("demo-0.1.0")?,
            outputs: BTreeMap::from([(
                OUTPUT_OUT.clone(),
                DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
            )]),
            inputs: BTreeSet::from([SingleDerivedPath::Opaque(rustc.store_path.clone())]),
            platform: PLATFORM.clone(),
            builder: rustc.real_path.clone_bytes(),
            args: args.into(),
            env,
            structured_attrs: None,
        };

        let clippy_drv = into_clippy_drv(drv, &tools, &[], None, &store_dir, None)?;
        assert!(!clippy_drv.env.contains_key(b"RUSTC_BOOTSTRAP".as_slice()));
        assert_eq!(
            clippy_drv.args,
            vec![
                bytes::Bytes::from("--emit=metadata"),
                bytes::Bytes::from("--crate-name=demo"),
            ]
        );
        Ok(())
    }

    #[test]
    fn codegen_backend_applies_to_regular_crates_and_skips_host_targets_and_clippy()
    -> eyre::Result<()> {
        assert_eq!(parse_codegen_backend(None), None);
        assert_eq!(parse_codegen_backend(Some("")), None);
        assert_eq!(parse_codegen_backend(Some("  ")), None);
        assert_eq!(
            parse_codegen_backend(Some(" cranelift ")),
            Some("cranelift".to_owned())
        );

        let lib = make_unit(&["lib"], &["lib"], "foo", CompileMode::Build);
        let bin = make_unit(&["bin"], &["bin"], "app", CompileMode::Build);
        let test = make_unit(&["test"], &["bin"], "it", CompileMode::Test);
        let proc_macro = make_unit(&["proc-macro"], &["proc-macro"], "pm", CompileMode::Build);
        let build_script = make_unit(
            &["custom-build"],
            &["bin"],
            "build-script-build",
            CompileMode::Build,
        );
        let mut with_profile_backend = make_unit(&["lib"], &["lib"], "bar", CompileMode::Build);
        with_profile_backend.profile.codegen_backend = Some("llvm".to_owned());

        assert!(should_use_codegen_backend(&lib, &lib.crate_types()));
        assert!(should_use_codegen_backend(&bin, &bin.crate_types()));
        assert!(should_use_codegen_backend(&test, &test.crate_types()));
        assert!(!should_use_codegen_backend(
            &proc_macro,
            &proc_macro.crate_types()
        ));
        assert!(!should_use_codegen_backend(
            &build_script,
            &build_script.crate_types()
        ));
        assert!(!should_use_codegen_backend(
            &with_profile_backend,
            &with_profile_backend.crate_types()
        ));

        // Proc-macros and build scripts must NOT get `-Z codegen-backend` or `RUSTC_BOOTSTRAP`.
        let mut pm_args = VecDeque::from([bytes::Bytes::from("--crate-name=pm")]);
        let mut pm_env = BTreeMap::new();
        apply_codegen_backend(
            &mut pm_args,
            &mut pm_env,
            &proc_macro,
            &proc_macro.crate_types(),
            Some("cranelift"),
        );
        assert_eq!(
            pm_args,
            VecDeque::from([bytes::Bytes::from("--crate-name=pm")])
        );
        assert!(!pm_env.contains_key(b"RUSTC_BOOTSTRAP".as_slice()));

        // Regular library gets `-Z codegen-backend=cranelift` and `RUSTC_BOOTSTRAP=1`.
        let mut args = VecDeque::from([
            bytes::Bytes::from("--emit=metadata,link"),
            bytes::Bytes::from("--crate-name=foo"),
            bytes::Bytes::from("-Zcodegen-backend=cranelift"),
        ]);
        let mut env = BTreeMap::new();
        apply_codegen_backend(
            &mut args,
            &mut env,
            &lib,
            &lib.crate_types(),
            Some("cranelift"),
        );
        assert_eq!(
            args,
            VecDeque::from([
                bytes::Bytes::from("--emit=metadata,link"),
                bytes::Bytes::from("--crate-name=foo"),
                bytes::Bytes::from("-Zcodegen-backend=cranelift"),
                bytes::Bytes::from("-Z"),
                bytes::Bytes::from("codegen-backend=cranelift"),
            ])
        );
        assert_eq!(
            env.get(b"RUSTC_BOOTSTRAP".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );

        // `into_clippy_drv` strips both `-Z codegen-backend=...` and `-Zcodegen-backend=...`
        // as well as internal `RUSTC_BOOTSTRAP`.
        let store_dir = StoreDir::default();
        let make_tool = |sp: &str, rel: &str| -> eyre::Result<tools::Tool> {
            let store_path = StorePath::from_str(sp)?;
            let real_path = store_path.to_absolute_path(&store_dir).join(rel);
            Ok(tools::Tool {
                store_path,
                real_path,
            })
        };
        let rustc = make_tool("00000000000000000000000000000001-rustc-1.97.1", "bin/rustc")?;
        let clippy = make_tool(
            "00000000000000000000000000000002-clippy-1.97.1",
            "bin/clippy-driver",
        )?;
        let dummy = make_tool("00000000000000000000000000000003-dummy", "bin/dummy")?;
        let tools = Tools {
            rustc: rustc.clone(),
            clippy_driver: Some(clippy),
            rustdoc: None,
            cargo: dummy.clone(),
            target_cc: dummy.clone(),
            host_cc: dummy.clone(),
            target_cxx: dummy.clone(),
            host_cxx: dummy.clone(),
            linker: None,
            env_wrap: dummy.clone(),
            build_wrap: dummy.clone(),
            target_env: dummy.clone(),
            test_run: dummy.clone(),
            collect: dummy.clone(),
            ln: dummy,
        };
        let drv = Derivation {
            name: StorePathName::from_str("foo-0.1.0")?,
            outputs: BTreeMap::from([(
                OUTPUT_OUT.clone(),
                DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
            )]),
            inputs: BTreeSet::from([SingleDerivedPath::Opaque(rustc.store_path.clone())]),
            platform: PLATFORM.clone(),
            builder: rustc.real_path.clone_bytes(),
            args: args.into(),
            env,
            structured_attrs: None,
        };

        let clippy_drv = into_clippy_drv(drv, &tools, &[], None, &store_dir, None)?;
        assert!(!clippy_drv.env.contains_key(b"RUSTC_BOOTSTRAP".as_slice()));
        assert_eq!(
            clippy_drv.args,
            vec![
                bytes::Bytes::from("--emit=metadata"),
                bytes::Bytes::from("--crate-name=foo"),
            ]
        );
        Ok(())
    }

    #[test]
    fn collect_drv_sets_prefer_local_and_disables_substitutes() -> eyre::Result<()> {
        let store_dir = StoreDir::default();
        let dummy_sp = StorePath::from_str("00000000000000000000000000000003-dummy")?;
        let dummy = tools::Tool {
            real_path: dummy_sp.to_absolute_path(&store_dir).join("bin/dummy"),
            store_path: dummy_sp,
        };
        let tools = Tools {
            rustc: dummy.clone(),
            clippy_driver: None,
            rustdoc: None,
            cargo: dummy.clone(),
            target_cc: dummy.clone(),
            host_cc: dummy.clone(),
            target_cxx: dummy.clone(),
            host_cxx: dummy.clone(),
            linker: None,
            env_wrap: dummy.clone(),
            build_wrap: dummy.clone(),
            target_env: dummy.clone(),
            test_run: dummy.clone(),
            collect: dummy.clone(),
            ln: dummy,
        };
        let drv = collect_drv(&tools, "test", &[])?;
        assert_eq!(
            drv.env.get(b"preferLocalBuild".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );
        assert_eq!(
            drv.env.get(b"allowSubstitutes".as_slice()),
            Some(&bytes::Bytes::from_static(b""))
        );
        Ok(())
    }
}
