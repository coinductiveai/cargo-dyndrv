//! The extra rustc flags cargo takes from the environment and its
//! configuration, which the unit graph does not report.
//!
//! The first source that is set wins, as in cargo's `extra_args`
//! (`src/compiler/build_context/target_info.rs`):
//!
//! 1. `CARGO_ENCODED_RUSTFLAGS`, separated by `\x1f`;
//! 2. `RUSTFLAGS`, separated by whitespace;
//! 3. `target.<triple>.rustflags`;
//! 4. `build.rustflags`.
//!
//! Configuration is read through `cargo config get`, so files, includes and
//! `CARGO_BUILD_RUSTFLAGS`-style variables resolve as cargo resolves them.
//! `target.'cfg(..)'.rustflags` tables are not read.
//!
//! Without `--target` the flags reach every unit. With it they reach only
//! units for the target, and build scripts and proc macros get none, as
//! under cargo.

use std::{
    path::Path,
    process::{Command, Stdio},
};

use color_eyre::eyre::{self, WrapErr as _};

pub struct RustFlags {
    flags: Vec<String>,
    cross: bool,
}

impl RustFlags {
    /// `target` is the triple units are built for: the `--target` given to
    /// cargo, or the host's. `cross` says whether `--target` was given.
    pub fn discover(cargo: &Path, target: &str, cross: bool) -> eyre::Result<Self> {
        let flags = if let Some(encoded) = std::env::var_os("CARGO_ENCODED_RUSTFLAGS") {
            let encoded = encoded
                .into_string()
                .map_err(|_| eyre::eyre!("CARGO_ENCODED_RUSTFLAGS is not UTF-8"))?;
            if encoded.is_empty() {
                Vec::new()
            } else {
                encoded.split('\x1f').map(str::to_owned).collect()
            }
        } else if let Some(flags) = std::env::var_os("RUSTFLAGS") {
            flags
                .into_string()
                .map_err(|_| eyre::eyre!("RUSTFLAGS is not UTF-8"))?
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        } else if let Some(flags) = config_flags(cargo, &format!("target.{target}.rustflags"))? {
            flags
        } else {
            config_flags(cargo, "build.rustflags")?.unwrap_or_default()
        };
        Ok(Self { flags, cross })
    }

    /// The flags for a unit; `platform` is its unit-graph platform, `None`
    /// for the host.
    pub fn for_unit(&self, platform: Option<&str>) -> &[String] {
        if self.cross && platform.is_none() {
            &[]
        } else {
            &self.flags
        }
    }
}

/// A rustflags value from cargo's configuration, a string of
/// whitespace-separated flags or an array of them.
fn config_flags(cargo: &Path, key: &str) -> eyre::Result<Option<Vec<String>>> {
    let output = Command::new(cargo)
        .args([
            "-Zunstable-options",
            "config",
            "get",
            "--format",
            "json-value",
            key,
        ])
        .stderr(Stdio::piped())
        .output()
        .wrap_err("running cargo config get")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("is not set") {
            return Ok(None);
        }
        eyre::bail!("cargo config get {key} failed: {stderr}");
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).wrap_err("parsing cargo config get output")?;
    let flags = match value {
        serde_json::Value::String(flags) => flags.split_whitespace().map(str::to_owned).collect(),
        serde_json::Value::Array(flags) => flags
            .into_iter()
            .map(|flag| match flag {
                serde_json::Value::String(flag) => Ok(flag),
                other => Err(eyre::eyre!("{key} holds a non-string: {other}")),
            })
            .collect::<eyre::Result<_>>()?,
        other => eyre::bail!("{key} is neither a string nor an array: {other}"),
    };
    Ok(Some(flags))
}
