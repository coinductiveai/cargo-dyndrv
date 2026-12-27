//! Cargo's unit graph, as `cargo <command> --unit-graph` prints it
//! (`src/compiler/unit_graph.rs` in cargo).

use std::{
    fmt,
    path::{Path, PathBuf},
    process::Stdio,
};

use color_eyre::eyre::{self, Context as _};

#[derive(PartialEq, Eq, Copy, Clone, Debug, Hash, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompileMode {
    Test,
    Build,
    /// Cargo serializes `Check { test }` without `test`, so a check graph
    /// cannot tell a target's check from its test-profile check. cargo-dyndrv
    /// lints from the test graph instead and never asks for this mode.
    Check,
    Doc,
    Doctest,
    Docscrape,
    RunCustomBuild,
}

#[derive(Debug, Hash, serde::Deserialize)]
pub struct Target {
    pub kind: Vec<String>,
    pub crate_types: Vec<String>,
    pub name: String,
    pub src_path: PathBuf,
    pub edition: String,
}

impl Target {
    /// Built for and run on the build machine: build scripts and proc macros
    /// (cargo's `Target::for_host`).
    pub fn for_host(&self) -> bool {
        self.is_custom_build() || self.kind.iter().any(|kind| kind == "proc-macro")
    }

    pub fn is_custom_build(&self) -> bool {
        self.kind.iter().any(|kind| kind == "custom-build")
    }

    /// The name rustc gives the crate: the target name with `-` as `_`.
    pub fn crate_name(&self) -> String {
        self.name.replace('-', "_")
    }
}

/// A debuginfo level: `0`, `1`, `2`, or a named level such as
/// `"line-tables-only"` (cargo's `TomlDebugInfo`).
#[derive(Debug, Hash, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub enum DebugInfo {
    Level(u32),
    Named(String),
}

impl DebugInfo {
    pub fn is_on(&self) -> bool {
        !matches!(self, DebugInfo::Level(0))
    }
}

impl fmt::Display for DebugInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DebugInfo::Level(level) => level.fmt(f),
            DebugInfo::Named(name) => name.fmt(f),
        }
    }
}

#[derive(Debug, Hash, serde::Deserialize)]
pub enum StripInner {
    None,
    Named(String),
}

/// Which symbols to strip. Cargo has already settled deferred values when it
/// prints the graph; both mean the same here.
#[derive(Debug, Hash, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strip {
    Resolved(StripInner),
    Deferred(StripInner),
}

impl Strip {
    pub fn named(&self) -> Option<&str> {
        match self {
            Strip::Resolved(inner) | Strip::Deferred(inner) => match inner {
                StripInner::None => None,
                StripInner::Named(name) => Some(name),
            },
        }
    }
}

/// `trim-paths`: `"none"`, another named scope, or a list of scopes.
#[derive(Debug, Hash, serde::Deserialize)]
#[serde(untagged)]
pub enum TrimPaths {
    Named(String),
    List(Vec<String>),
}

impl Default for TrimPaths {
    fn default() -> Self {
        Self::Named("none".to_owned())
    }
}

impl TrimPaths {
    pub fn is_none(&self) -> bool {
        match self {
            TrimPaths::Named(name) => name == "none",
            TrimPaths::List(list) => list.is_empty(),
        }
    }
}

#[derive(Debug, Hash, serde::Deserialize)]
pub struct Profile {
    pub name: String,
    pub opt_level: String,
    /// `"off"`, `"true"`, `"false"`, or a named setting such as `"thin"`.
    pub lto: String,
    pub codegen_backend: Option<String>,
    pub codegen_units: Option<u32>,
    pub debuginfo: DebugInfo,
    pub split_debuginfo: Option<String>,
    pub debug_assertions: bool,
    pub overflow_checks: bool,
    pub rpath: bool,
    pub incremental: bool,
    pub panic: String,
    pub strip: Strip,
    /// Unstable `profile-rustflags`; absent when empty.
    #[serde(default)]
    pub rustflags: Vec<String>,
    #[serde(default)]
    pub trim_paths: TrimPaths,
}

#[derive(Debug, Hash, serde::Deserialize)]
pub struct Dependency {
    pub index: usize,
    pub extern_crate_name: String,
}

#[derive(Debug, Hash, serde::Deserialize)]
pub struct Unit {
    pub pkg_id: String,
    pub target: Target,
    pub profile: Profile,
    pub platform: Option<String>,
    pub mode: CompileMode,
    pub features: Vec<String>,
    pub dependencies: Vec<Dependency>,
}

impl Unit {
    /// The crate types rustc builds: a test is a binary whatever its target.
    pub fn crate_types(&self) -> Vec<&str> {
        if self.mode == CompileMode::Test {
            vec!["bin"]
        } else {
            self.target.crate_types.iter().map(String::as_str).collect()
        }
    }

    /// A unit whose output is an executable: a binary, a test, or a compiled
    /// build script.
    pub fn is_executable(&self) -> bool {
        self.crate_types() == ["bin"]
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct UnitGraph {
    pub version: u32,
    pub units: Vec<Unit>,
    pub roots: Vec<usize>,
}

impl UnitGraph {
    pub fn discover(cargo_path: &Path, cargo_args: &[String]) -> eyre::Result<Self> {
        let output = std::process::Command::new(cargo_path)
            .args(cargo_args)
            .arg("-Z")
            .arg("unstable-options")
            .arg("--unit-graph")
            .stderr(Stdio::inherit())
            .output()
            .wrap_err("Executing cargo")?;

        if !output.status.success() {
            eyre::bail!(
                "Cargo failed with error {}",
                output.status.code().unwrap_or(-1)
            )
        }

        let graph: Self = serde_json::from_slice(&output.stdout)?;
        if graph.version != 1 {
            eyre::bail!("Unsupported unit graph version {}", graph.version);
        }
        Ok(graph)
    }
}
