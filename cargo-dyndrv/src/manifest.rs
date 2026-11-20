//! What cargo reads from a package's `Cargo.toml` that neither the unit graph
//! nor `cargo metadata` reports: `[lints]` and `harness`.

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
};

use color_eyre::eyre::{self, WrapErr as _};

use crate::unit_graph::Target;

/// A package manifest, with the manifest of its workspace for inherited keys.
pub struct Manifest {
    path: PathBuf,
    table: toml::Table,
}

impl Manifest {
    pub fn read(path: &Path) -> eyre::Result<Self> {
        let text = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        let table = text
            .parse()
            .wrap_err_with(|| format!("parsing {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            table,
        })
    }

    /// `package.<key>`, following `<key>.workspace = true` to the workspace's
    /// `[workspace.package]`.
    pub fn package_value(&self, key: &str) -> eyre::Result<Option<toml::Value>> {
        let Some(value) = self
            .table
            .get("package")
            .and_then(|package| package.get(key))
        else {
            return Ok(None);
        };
        if !inherits(value) {
            return Ok(Some(value.clone()));
        }
        let workspace = self.workspace()?;
        match workspace
            .table
            .get("workspace")
            .and_then(|ws| ws.get("package"))
            .and_then(|package| package.get(key))
        {
            Some(value) => Ok(Some(value.clone())),
            None => eyre::bail!(
                "{} inherits package.{key} from a workspace that does not set it",
                self.path.display()
            ),
        }
    }

    /// The manifest of the nearest directory above the package, or the
    /// package itself, with a `[workspace]` table.
    fn workspace(&self) -> eyre::Result<Manifest> {
        if self.table.contains_key("workspace") {
            return Self::read(&self.path);
        }
        for dir in self.path.ancestors().skip(2) {
            let candidate = dir.join("Cargo.toml");
            if candidate.is_file() {
                let manifest = Self::read(&candidate)?;
                if manifest.table.contains_key("workspace") {
                    return Ok(manifest);
                }
            }
        }
        eyre::bail!(
            "{} inherits from a workspace, but none was found above it",
            self.path.display()
        )
    }

    /// The rustc flags of the package's `[lints]`, as cargo's
    /// `lints_to_rustflags` makes them: ordered by priority, then by name in
    /// reverse so that groups such as `all` come last, then
    /// `[lints.rust.unexpected_cfgs.check-cfg]`.
    pub fn lint_rustflags(&self) -> eyre::Result<Vec<String>> {
        let Some(lints) = self.table.get("lints") else {
            return Ok(Vec::new());
        };
        let workspace;
        let lints = if inherits(lints) {
            workspace = self.workspace()?;
            match workspace
                .table
                .get("workspace")
                .and_then(|ws| ws.get("lints"))
            {
                Some(lints) => lints,
                None => eyre::bail!(
                    "{} inherits [lints] from a workspace without [workspace.lints]",
                    self.path.display()
                ),
            }
        } else {
            lints
        };
        let lints = lints
            .as_table()
            .ok_or_else(|| eyre::eyre!("[lints] is not a table"))?;

        let mut flags = Vec::new();
        for (tool, tool_lints) in lints {
            if tool == "cargo" {
                continue;
            }
            let tool_lints = tool_lints
                .as_table()
                .ok_or_else(|| eyre::eyre!("[lints.{tool}] is not a table"))?;
            for (name, config) in tool_lints {
                let (level, priority) = match config {
                    toml::Value::String(level) => (level.as_str(), 0),
                    toml::Value::Table(table) => (
                        table
                            .get("level")
                            .and_then(toml::Value::as_str)
                            .unwrap_or(""),
                        table
                            .get("priority")
                            .and_then(toml::Value::as_integer)
                            .unwrap_or(0),
                    ),
                    _ => eyre::bail!("lints.{tool}.{name} is neither a level nor a table"),
                };
                let flag = match level {
                    "forbid" => "--forbid",
                    "deny" => "--deny",
                    "warn" => "--warn",
                    "allow" => "--allow",
                    other => eyre::bail!("lints.{tool}.{name} has the unknown level `{other}`"),
                };
                let option = if tool == "rust" {
                    format!("{flag}={name}")
                } else {
                    format!("{flag}={tool}::{name}")
                };
                flags.push((priority, Reverse(name.as_str()), option));
            }
        }
        flags.sort();
        let mut flags: Vec<String> = flags.into_iter().map(|(_, _, option)| option).collect();

        let check_cfg = lints
            .get("rust")
            .and_then(|rust| rust.get("unexpected_cfgs"))
            .and_then(|lint| lint.get("check-cfg"))
            .and_then(toml::Value::as_array);
        for cfg in check_cfg.into_iter().flatten() {
            let cfg = cfg
                .as_str()
                .ok_or_else(|| eyre::eyre!("unexpected_cfgs.check-cfg holds a non-string"))?;
            flags.push("--check-cfg".to_owned());
            flags.push(cfg.to_owned());
        }
        Ok(flags)
    }

    /// Whether the target runs under libtest, `harness = true` unless the
    /// manifest's entry for the target says otherwise.
    pub fn harness(&self, target: &Target) -> bool {
        let entry = |value: &toml::Value| {
            value.get("name").and_then(toml::Value::as_str) == Some(target.name.as_str())
        };
        let table_key = |kind: &str| match kind {
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" => Some("lib"),
            "bin" => Some("bin"),
            "test" => Some("test"),
            "bench" => Some("bench"),
            "example" => Some("example"),
            _ => None,
        };
        let Some(key) = target.kind.iter().find_map(|kind| table_key(kind)) else {
            return true;
        };
        let declared = match self.table.get(key) {
            Some(toml::Value::Array(entries)) => entries.iter().find(|value| entry(value)),
            Some(lib @ toml::Value::Table(_)) => Some(lib),
            _ => None,
        };
        declared
            .and_then(|value| value.get("harness"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(true)
    }
}

fn inherits(value: &toml::Value) -> bool {
    value
        .as_table()
        .and_then(|table| table.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(dir: &Path, relative: &str, text: &str) -> eyre::Result<Manifest> {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, text)?;
        Manifest::read(&path)
    }

    #[test]
    fn lints_follow_cargo_order() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest = manifest(
            dir.path(),
            "Cargo.toml",
            r#"
            [package]
            name = "a"
            [lints.rust]
            unsafe_code = "forbid"
            unexpected_cfgs = { level = "warn", check-cfg = ['cfg(tokio_unstable)'] }
            [lints.clippy]
            all = { level = "deny", priority = -1 }
            unwrap_used = "deny"
            [lints.cargo]
            anything = "warn"
            "#,
        )?;
        assert_eq!(
            manifest.lint_rustflags()?,
            [
                "--deny=clippy::all",
                "--deny=clippy::unwrap_used",
                "--forbid=unsafe_code",
                "--warn=unexpected_cfgs",
                "--check-cfg",
                "cfg(tokio_unstable)",
            ]
        );
        Ok(())
    }

    #[test]
    fn lints_inherited_from_the_workspace() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        manifest(
            dir.path(),
            "Cargo.toml",
            "[workspace]\n[workspace.lints.clippy]\npanic = \"deny\"\n",
        )?;
        let member = manifest(
            dir.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\n[lints]\nworkspace = true\n",
        )?;
        assert_eq!(member.lint_rustflags()?, ["--deny=clippy::panic"]);
        Ok(())
    }

    #[test]
    fn harness_defaults_on_and_reads_entries() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest = manifest(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"a\"\n[[test]]\nname = \"custom\"\nharness = false\n",
        )?;
        let target = |kind: &str, name: &str| Target {
            kind: vec![kind.to_owned()],
            crate_types: vec!["bin".to_owned()],
            name: name.to_owned(),
            src_path: PathBuf::new(),
            edition: "2024".to_owned(),
        };
        assert!(!manifest.harness(&target("test", "custom")));
        assert!(manifest.harness(&target("test", "other")));
        assert!(manifest.harness(&target("lib", "a")));
        Ok(())
    }
}
