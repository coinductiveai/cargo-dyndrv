//! The files of a package, as cargo decides them for a package that is not
//! already packaged.
//!
//! Hashing a crate's whole directory breaks down on git dependencies: a crate
//! at a repository root drags in every other crate of the repository, and test
//! fixtures that `exclude` keeps out of the package still land in its source.
//! helios-fhir's `crates/fhir` is 1.1 GB on disk and 36 MB as a package.
//!
//! This follows cargo's `_list_files` and `list_files_walk` in
//! `src/sources/path.rs`, the rules cargo fingerprints path and git sources
//! by. Cargo prefers the git index when the package is tracked in one; this
//! walks the file system the way cargo does when it is not. The difference is
//! that untracked files are kept and tracked dotfiles are dropped.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use walkdir::WalkDir;

use crate::manifest::Manifest;

/// Which files of a package cargo would build from.
pub struct PackageFiles {
    root: PathBuf,
    rules: Rules,
}

enum Rules {
    /// `package.include`: only the files it matches.
    Include(Gitignore),
    /// `package.exclude`, plus cargo's default of skipping dotfiles.
    Exclude(Gitignore),
}

impl PackageFiles {
    /// Reads the `include` and `exclude` rules of the package whose manifest
    /// is `manifest_path`.
    pub fn new(manifest_path: &Path) -> eyre::Result<Self> {
        let root = manifest_path
            .parent()
            .ok_or_eyre("manifest has no parent directory")?
            .to_path_buf();
        let manifest = Manifest::read(manifest_path)?;
        let include = patterns(&manifest, "include")?;
        let exclude = patterns(&manifest, "exclude")?;

        let rules = if include.is_empty() {
            // Cargo skips dotfiles when no git index guides it
            // (rust-lang/cargo#7183).
            let mut builder = GitignoreBuilder::new(&root);
            builder.add_line(None, ".*")?;
            for rule in &exclude {
                builder.add_line(None, rule)?;
            }
            Rules::Exclude(builder.build()?)
        } else {
            let mut builder = GitignoreBuilder::new(&root);
            for rule in &include {
                builder.add_line(None, rule)?;
            }
            Rules::Include(builder.build()?)
        };
        Ok(Self { root, rules })
    }

    /// Whether `path`, below the package root, belongs to the package.
    fn keeps(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        if relative == Path::new("Cargo.toml") || relative == Path::new("Cargo.lock") {
            return true;
        }
        match &self.rules {
            Rules::Exclude(exclude) => !exclude
                .matched_path_or_any_parents(relative, is_dir)
                .is_ignore(),
            // Include rules name files, so every directory is walked.
            Rules::Include(_) if is_dir => true,
            Rules::Include(include) => include
                .matched_path_or_any_parents(relative, false)
                .is_ignore(),
        }
    }

    /// The package's files, relative to its root.
    pub fn list(&self) -> eyre::Result<Vec<PathBuf>> {
        let walk = WalkDir::new(&self.root)
            .follow_links(true)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                let is_dir = entry.file_type().is_dir();
                if !self.keeps(path, is_dir) {
                    return false;
                }
                // Nix build symlinks at the package root.
                if entry.depth() == 1
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name == "result" || name.starts_with("result-"))
                {
                    return false;
                }
                if !is_dir {
                    return true;
                }
                // Another package, which cargo builds from its own files.
                if path.join("Cargo.toml").exists() {
                    return false;
                }
                // The package's own build output.
                !(entry.depth() == 1 && entry.file_name() == "target")
            });

        let mut files = Vec::new();
        for entry in walk {
            let entry = entry.wrap_err("walking package source")?;
            if entry.file_type().is_dir() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(&self.root)
                .wrap_err("walked outside the package root")?;
            files.push(relative.to_path_buf());
        }
        Ok(files)
    }

    /// Copies the package's files into `dest`, which must be empty.
    /// Symlinks are copied as the files they point to, as cargo reads them.
    pub fn stage(&self, dest: &Path) -> eyre::Result<()> {
        for relative in self.list()? {
            let to = dest.join(&relative);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(self.root.join(&relative), &to)
                .wrap_err_with(|| format!("copying {}", relative.display()))?;
        }
        Ok(())
    }
}

/// `package.include` or `package.exclude` as a list of patterns.
fn patterns(manifest: &Manifest, key: &str) -> eyre::Result<Vec<String>> {
    let Some(value) = manifest.package_value(key)? else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or_else(|| eyre::eyre!("package.{key} is not an array"))?
        .iter()
        .map(|rule| {
            rule.as_str()
                .map(str::to_owned)
                .ok_or_else(|| eyre::eyre!("package.{key} holds a non-string"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, contents: &str) -> eyre::Result<()> {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
        Ok(())
    }

    fn listed(root: &Path) -> eyre::Result<Vec<String>> {
        let mut files: Vec<String> = PackageFiles::new(&root.join("Cargo.toml"))?
            .list()?
            .into_iter()
            .map(|path| path.display().to_string())
            .collect();
        files.sort();
        Ok(files)
    }

    #[test]
    fn exclude_drops_matches_dotfiles_subpackages_and_target() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"a\"\nexclude = [\"tests/data/**\"]\n",
        )?;
        write(root, "src/lib.rs", "")?;
        write(root, "tests/it.rs", "")?;
        write(root, "tests/data/huge.json", "{}")?;
        write(root, ".hidden", "")?;
        write(root, "target/debug/junk", "")?;
        write(root, "result", "nix-build-output")?;
        write(root, "result-bin/bin/a", "nix-build-output")?;
        write(root, "nested/Cargo.toml", "[package]\nname = \"b\"\n")?;
        write(root, "nested/src/lib.rs", "")?;
        assert_eq!(listed(root)?, ["Cargo.toml", "src/lib.rs", "tests/it.rs"]);
        Ok(())
    }

    #[test]
    fn include_keeps_only_matches_and_the_manifest() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"a\"\ninclude = [\"/src/**\", \".keep\"]\n",
        )?;
        write(root, "Cargo.lock", "")?;
        write(root, "src/lib.rs", "")?;
        write(root, ".keep", "")?;
        write(root, "corpus/big.txt", "")?;
        assert_eq!(
            listed(root)?,
            [".keep", "Cargo.lock", "Cargo.toml", "src/lib.rs"]
        );
        Ok(())
    }

    #[test]
    fn exclude_inherited_from_the_workspace() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = dir.path();
        write(
            ws,
            "Cargo.toml",
            "[workspace]\n[workspace.package]\nexclude = [\"fixtures\"]\n",
        )?;
        let root = ws.join("crates/a");
        write(
            &root,
            "Cargo.toml",
            "[package]\nname = \"a\"\nexclude.workspace = true\n",
        )?;
        write(&root, "src/lib.rs", "")?;
        write(&root, "fixtures/x", "")?;
        assert_eq!(listed(&root)?, ["Cargo.toml", "src/lib.rs"]);
        Ok(())
    }
}
