use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{Seek as _, SeekFrom},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, LazyLock, OnceLock},
};

use cargo_metadata::camino::{Utf8Path, Utf8PathBuf};
use color_eyre::eyre::{self, Context};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::{
    derivation::{Derivation, DerivationOutput},
    derived_path::{OutputName, SingleDerivedPath},
    placeholder::Placeholder,
};
use harmonia_store_path::{StoreDir, StorePath, StorePathName};
use harmonia_store_remote::DaemonStore;
use harmonia_utils_hash::Algorithm::SHA256;
use tokio::sync::Mutex;

use crate::{
    package_files::PackageFiles,
    tools::{Tool, Tools},
    util::{CloneBytes, IntoBytes},
};

// TODO: won't work on all platforms, perhaps could be truly static
pub static PLATFORM: LazyLock<bytes::Bytes> =
    LazyLock::new(|| format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS).into());

pub static OUTPUT_OUT: LazyLock<OutputName> = LazyLock::new(OutputName::default);
pub static OUTPUT_FLAGS: LazyLock<OutputName> =
    LazyLock::new(|| OutputName::from_str("flags").unwrap());

pub fn is_in_derivation() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| std::env::var_os("CARGO_DYNDRV_IN_DRV").is_some())
}

pub fn allow_substitutes() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| {
        allow_substitutes_from_value(
            std::env::var("CARGO_DYNDRV_ALLOW_SUBSTITUTES")
                .ok()
                .as_deref(),
        )
    })
}

fn allow_substitutes_from_value(value: Option<&str>) -> bool {
    matches!(value, Some("1"))
}

pub fn daemon_path() -> PathBuf {
    if let Ok(from_env) = std::env::var("NIX_REMOTE") {
        from_env
            .strip_prefix("unix://")
            .map(ToString::to_string)
            .unwrap_or(from_env)
            .into()
    } else {
        "/nix/var/nix/daemon-socket/socket".into()
    }
}

/// Adds the source of `package` to the store, once per package root.
///
/// A registry package is already packaged, so its directory goes in as is.
/// Any other package goes in as the files cargo would build it from.
pub async fn add_package_source<T: DaemonStore>(
    store: &mut T,
    package: &cargo_metadata::Package,
    name: &str,
) -> eyre::Result<StorePath> {
    static CACHE_MUTEX: Mutex<Option<HashMap<PathBuf, StorePath>>> = Mutex::const_new(None);
    let mut guard = CACHE_MUTEX.lock().await;
    let cache = guard.get_or_insert_default();

    let manifest_path = package.manifest_path.as_std_path();
    let raw_root = manifest_path
        .parent()
        .ok_or_else(|| eyre::eyre!("manifest has no parent directory"))?;
    // Canonicalize so symlinked vendored crate directories (such as those
    // produced by `craneLib.vendorCargoDeps`) are added as real directories
    // rather than dangling symlinks.
    let root = std::fs::canonicalize(raw_root)
        .wrap_err_with(|| format!("canonicalizing package root {}", raw_root.display()))?;
    if let Some(store_path) = cache.get(&root) {
        return Ok(store_path.clone());
    }

    let is_registry = package.source.as_ref().is_some_and(|source| {
        source.repr.starts_with("registry+") || source.repr.starts_with("sparse+")
    });
    let staged;
    let nar_root = if is_registry {
        root.as_path()
    } else {
        let canonical_manifest = root.join(
            manifest_path
                .file_name()
                .ok_or_else(|| eyre::eyre!("manifest has no file name"))?,
        );
        staged = tempfile::tempdir()?;
        PackageFiles::new(&canonical_manifest)?.stage(staged.path())?;
        staged.path()
    };

    let store_path = add_dir_to_store(store, nar_root, name).await?;
    cache.insert(root, store_path.clone());
    Ok(store_path)
}

/// Returns whether an entry should be excluded when archiving crate sources.
///
/// VCS and tool state directories are skipped at any depth; build outputs
/// (`target`, `result`, `result-*`) are skipped at the crate root so nested
/// Rust modules like `src/target/` or `src/result/` are preserved.
/// Documentation files like `README.md` are never stripped because crates
/// commonly embed them with `include_str!("../README.md")`.
fn is_junk_source_entry(name: &str, at_root: bool) -> bool {
    if matches!(name, ".git" | ".direnv" | ".prevtest" | ".jj") {
        return true;
    }
    at_root && (matches!(name, "target" | "result") || name.starts_with("result-"))
}

struct FilteredFileSystem {
    root: Utf8PathBuf,
}

impl nix_nar::FileSystem for FilteredFileSystem {
    type File = std::fs::File;

    fn metadata(&self, path: &Utf8Path) -> std::io::Result<nix_nar::FileSystemMetadata> {
        nix_nar::NativeFileSystem {}.metadata(path)
    }

    fn read_dir(&self, path: &Utf8Path) -> std::io::Result<Vec<String>> {
        let at_root = path == self.root;
        let entries = nix_nar::NativeFileSystem {}.read_dir(path)?;
        Ok(entries
            .into_iter()
            .filter(|name| !is_junk_source_entry(name, at_root))
            .collect())
    }

    fn open(&self, path: &Utf8Path) -> std::io::Result<Self::File> {
        nix_nar::NativeFileSystem {}.open(path)
    }
}

/// Encodes `dir` (resolving symlinks on `dir` itself) as a Nix NAR in a
/// temporary file rewound to the start, excluding VCS and build-junk entries.
fn encode_dir_nar(dir: &Path) -> eyre::Result<std::fs::File> {
    let canonical = std::fs::canonicalize(dir)
        .wrap_err_with(|| format!("canonicalizing directory {}", dir.display()))?;
    let root = Utf8PathBuf::from_path_buf(canonical.clone())
        .map_err(|p| eyre::eyre!("directory path is not valid UTF-8: {}", p.display()))?;
    let mut nar = tempfile::tempfile()?;
    let mut encoder =
        nix_nar::Encoder::new_with_filesystem(&canonical, FilteredFileSystem { root })?;
    std::io::copy(&mut encoder, &mut nar)?;
    nar.seek(SeekFrom::Start(0))?;
    Ok(nar)
}

/// Adds a directory to the store as a content-addressed NAR.
pub async fn add_dir_to_store<T: DaemonStore>(
    store: &mut T,
    dir: &Path,
    name: &str,
) -> eyre::Result<StorePath> {
    // Encode to a file and stream that to the daemon, so a large crate never
    // sits in memory whole.
    let nar = encode_dir_nar(dir)?;
    let nar = tokio::io::BufReader::new(tokio::fs::File::from_std(nar));
    Ok(store
        .add_ca_to_store(
            name,
            ContentAddressMethodAlgorithm::NixArchive(SHA256),
            &Default::default(),
            false,
            nar,
        )
        .await?
        .path)
}

pub async fn add_drv_to_store<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    mut drv: Derivation,
    drv_name: &str,
) -> eyre::Result<StorePath> {
    if !allow_substitutes() {
        // Without a CA-capable binary cache, asking every substituter about
        // hundreds of crate derivations took minutes before the first build
        // started. Nix reads any value but "1" as false.
        drv.env.insert("allowSubstitutes".into(), "".into());
    }
    let refs = drv.inputs.iter().map(|p| p.root_path().clone()).collect();
    let buf = harmonia_store_aterm::print_derivation_aterm(store_dir, &drv.into_full());
    Ok(store
        .add_ca_to_store(
            &format!("{}.drv", drv_name),
            ContentAddressMethodAlgorithm::Text,
            &refs,
            false,
            buf.as_slice(),
        )
        .await?
        .path)
}

pub async fn submit_wrapper<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    ln: &Tool,
    unit_name: &str,
    base_drv: &StorePath,
) -> eyre::Result<()> {
    // We're only allowed to submit if the name is correct.
    // The easiest way to do this without breaking the inner loop is a symlink
    // If we're running in nixpkgs, we'll get a $name environment variable with the
    // derivation name. outputs should be named "$name-$output_name.drv"
    let base_name = std::env::var("name")
        .wrap_err("could not read derivation name, is this in nixpkgs stdenv?")?;

    let output_name = format!("{}.drv", unit_name);
    let drv_name = format!("{}-{}", base_name, unit_name);

    let wrapper_drv = Derivation {
        name: StorePathName::from_str(&drv_name)?,
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
        )]),
        inputs: BTreeSet::from([
            SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(base_drv.clone())),
                output: OUTPUT_OUT.clone(),
            },
            SingleDerivedPath::Opaque(ln.store_path.clone()),
        ]),
        platform: PLATFORM.clone(),
        builder: ln.real_path.clone_bytes(),
        args: Vec::from([
            "-s".into(),
            Placeholder::ca_output(base_drv, &OUTPUT_OUT)
                .render()
                .into_bytes(),
            Placeholder::standard_output(&OUTPUT_OUT)
                .render()
                .into_bytes(),
        ]),

        env: BTreeMap::new(),
        structured_attrs: None,
    };

    let wrapper_drv_path = add_drv_to_store(store, store_dir, wrapper_drv, &drv_name).await?;

    store
        .submit_output(
            &SingleDerivedPath::Opaque(wrapper_drv_path),
            &OutputName::from_str(&output_name)?,
        )
        .await?;

    Ok(())
}

fn target_env_vars(rustc_bootstrap: Option<&str>) -> BTreeMap<bytes::Bytes, bytes::Bytes> {
    // Cargo queries `rustc --print=cfg` with its own environment: `RUSTC_BOOTSTRAP`
    // enables unstable cfgs (e.g. `target_has_reliable_f16`) that build scripts read.
    rustc_bootstrap
        .map(|value| BTreeMap::from([("RUSTC_BOOTSTRAP".into(), value.to_owned().into())]))
        .unwrap_or_default()
}

pub async fn target_env_drv<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    tools: &Tools,
    target: &Option<String>,
) -> eyre::Result<StorePath> {
    static CACHE_MUTEX: Mutex<Option<HashMap<Option<String>, StorePath>>> = Mutex::const_new(None);
    let mut guard = CACHE_MUTEX.lock().await;
    let cache = guard.get_or_insert_default();
    if let Some(cached) = cache.get(target) {
        return Ok(cached.clone());
    }

    let name = StorePathName::from_str(&format!(
        "cargo-cfg-{}",
        target.as_deref().unwrap_or("host")
    ))?;
    let rustc_bootstrap = std::env::var("RUSTC_BOOTSTRAP").ok();
    let drv = Derivation {
        name: name.clone(),
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Flat(SHA256)),
        )]),
        inputs: BTreeSet::from([
            SingleDerivedPath::Opaque(tools.rustc.store_path.clone()),
            SingleDerivedPath::Opaque(tools.target_env.store_path.clone()),
        ]),
        platform: PLATFORM.clone(),
        builder: tools.target_env.real_path.clone_bytes(),
        args: Vec::from([
            tools.rustc.real_path.clone_bytes(),
            target.clone().unwrap_or_default().into(),
            Placeholder::standard_output(&OUTPUT_OUT)
                .render()
                .clone_bytes(),
        ]),
        env: target_env_vars(rustc_bootstrap.as_deref()),
        structured_attrs: None,
    };

    let path = add_drv_to_store(store, store_dir, drv, &name).await?;
    cache.insert(target.clone(), path.clone());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn allow_substitutes_only_enabled_for_one() {
        assert!(!allow_substitutes_from_value(None));
        assert!(!allow_substitutes_from_value(Some("")));
        assert!(!allow_substitutes_from_value(Some("0")));
        assert!(!allow_substitutes_from_value(Some("true")));
        assert!(allow_substitutes_from_value(Some("1")));
    }

    #[test]
    fn encode_dir_nar_dereferences_symlinked_crate_dir() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let real_crate = dir.path().join("real-crate");
        std::fs::create_dir(&real_crate)?;
        std::fs::write(real_crate.join("Cargo.toml"), "[package]\nname = \"a\"\n")?;

        let symlink_crate = dir.path().join("vendored-crate");
        std::os::unix::fs::symlink(&real_crate, &symlink_crate)?;

        let mut real_bytes = Vec::new();
        encode_dir_nar(&real_crate)?.read_to_end(&mut real_bytes)?;

        let mut symlink_bytes = Vec::new();
        encode_dir_nar(&symlink_crate)?.read_to_end(&mut symlink_bytes)?;

        assert_eq!(symlink_bytes, real_bytes);
        // Sanity check: the NAR encodes a directory containing Cargo.toml, not a symlink.
        assert!(
            symlink_bytes
                .windows(b"Cargo.toml".len())
                .any(|w| w == b"Cargo.toml")
        );
        Ok(())
    }

    #[test]
    fn encode_dir_nar_filters_junk_and_preserves_crate_files() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        let write = |rel: &str, contents: &str| -> eyre::Result<()> {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, contents)?;
            Ok(())
        };

        // Files that must be preserved (including README.md and nested src/target, src/result).
        write("Cargo.toml", "[package]\nname = \"a\"\n")?;
        write("README.md", "# crate docs\n")?;
        write("src/lib.rs", "pub mod target; pub mod result;\n")?;
        write("src/target/mod.rs", "")?;
        write("src/result/mod.rs", "")?;

        // VCS and build-junk directories/files that must be excluded.
        write(".git/HEAD", "ref: refs/heads/main\n")?;
        write("target/debug/liba.rlib", "junk")?;
        write(".direnv/flake-profile", "junk")?;
        write(".prevtest/run.log", "junk")?;
        write(".jj/repo/store", "junk")?;
        write("result", "nix-symlink-or-file")?;
        write("result-bin/bin/a", "junk")?;
        write("src/.git/config", "nested-vcs")?;

        let nar = encode_dir_nar(root)?;
        let decoder = nix_nar::Decoder::new(nar)?;
        let mut paths: Vec<String> = Vec::new();
        for entry in decoder.entries()? {
            let entry = entry?;
            if let Some(path) = entry.path {
                paths.push(path.into_string());
            }
        }
        paths.sort();

        assert_eq!(
            paths,
            [
                "Cargo.toml",
                "README.md",
                "src",
                "src/lib.rs",
                "src/result",
                "src/result/mod.rs",
                "src/target",
                "src/target/mod.rs",
            ]
        );
        Ok(())
    }

    #[test]
    fn target_env_vars_forwards_rustc_bootstrap() {
        assert!(target_env_vars(None).is_empty());
        let env = target_env_vars(Some("1"));
        assert_eq!(
            env.get(b"RUSTC_BOOTSTRAP".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );
    }
}
