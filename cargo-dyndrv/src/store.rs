use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsString,
    io::{Seek as _, SeekFrom},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowSubstitutes {
    Never,
    DepsOnly,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrvKind {
    /// Trivial helper derivations (`collect`, `target-env`, `submit_wrapper`):
    /// always built locally and never substituted.
    Trivial,
    /// Local workspace / path crate derivations.
    Local,
    /// Third-party registry or git dependency derivations.
    Dependency,
}

impl AllowSubstitutes {
    fn from_value(value: Option<&str>) -> Self {
        match value {
            Some("1" | "all") => Self::All,
            Some("deps") => Self::DepsOnly,
            _ => Self::Never,
        }
    }

    pub fn allows(self, kind: DrvKind) -> bool {
        match (self, kind) {
            (_, DrvKind::Trivial) => false,
            (Self::Never, _) => false,
            (Self::DepsOnly, DrvKind::Dependency) => true,
            (Self::DepsOnly, DrvKind::Local) => false,
            (Self::All, DrvKind::Local | DrvKind::Dependency) => true,
        }
    }
}

pub fn allow_substitutes() -> AllowSubstitutes {
    static VALUE: OnceLock<AllowSubstitutes> = OnceLock::new();
    *VALUE.get_or_init(|| {
        AllowSubstitutes::from_value(
            std::env::var("CARGO_DYNDRV_ALLOW_SUBSTITUTES")
                .ok()
                .as_deref(),
        )
    })
}

pub fn prefer_local_workspace() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| {
        prefer_local_workspace_from_value(
            std::env::var("CARGO_DYNDRV_PREFER_LOCAL_WORKSPACE")
                .ok()
                .as_deref(),
        )
    })
}

fn prefer_local_workspace_from_value(value: Option<&str>) -> bool {
    matches!(value, Some("1"))
}

/// Applies Nix scheduling attributes (`allowSubstitutes`, `preferLocalBuild`)
/// to `drv` based on its `DrvKind`.
pub fn apply_scheduling_env(
    drv: &mut Derivation,
    kind: DrvKind,
    allow_substitutes: AllowSubstitutes,
    prefer_local_workspace: bool,
) {
    if !allow_substitutes.allows(kind) {
        // Without a CA-capable binary cache (or for local/trivial drvs), asking
        // every substituter about derivations wastes seconds on 404s. Nix reads
        // any value but "1" as false.
        drv.env.insert("allowSubstitutes".into(), "".into());
    }
    if kind == DrvKind::Trivial || (kind == DrvKind::Local && prefer_local_workspace) {
        drv.env.insert("preferLocalBuild".into(), "1".into());
    }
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

/// If `root` is already a direct child of `store_dir` (e.g.
/// `/nix/store/<hash>-<crate>-<ver>`, as produced by `craneLib.vendorCargoDeps`),
/// parses and returns its `StorePath` with zero NAR encoding and zero daemon RPC.
fn existing_store_path(store_dir: &StoreDir, root: &Path) -> Option<StorePath> {
    if root.parent() != Some(store_dir.to_path()) {
        return None;
    }
    store_dir.parse(root.to_str()?).ok()
}

#[derive(Debug)]
struct PendingPackageSource {
    root: PathBuf,
    manifest_name: OsString,
    is_registry: bool,
    name: String,
}

#[derive(Debug)]
struct PreparedPackageNar {
    root: PathBuf,
    name: String,
    nar: std::fs::File,
}

#[derive(Debug)]
struct PartitionedPackageSources {
    /// Mapping from `pkg_id` to canonical package root.
    pkg_roots: HashMap<String, PathBuf>,
    /// Package roots already present as direct children of `store_dir`.
    resolved: HashMap<PathBuf, StorePath>,
    /// Package roots that need staging and NAR encoding.
    pending: Vec<PendingPackageSource>,
}

/// Deduplicates `packages` by canonical package root and splits them into
/// already-in-store roots and pending roots that need staging + NAR encoding.
fn partition_package_sources<'a, I>(
    store_dir: &StoreDir,
    packages: I,
) -> eyre::Result<PartitionedPackageSources>
where
    I: IntoIterator<Item = (&'a cargo_metadata::Package, String)>,
{
    let mut pkg_roots: HashMap<String, PathBuf> = HashMap::new();
    let mut resolved: HashMap<PathBuf, StorePath> = HashMap::new();
    let mut pending: Vec<PendingPackageSource> = Vec::new();
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();

    for (package, name) in packages {
        if pkg_roots.contains_key(&package.id.repr) {
            continue;
        }
        let manifest_path = package.manifest_path.as_std_path();
        let raw_root = manifest_path
            .parent()
            .ok_or_else(|| eyre::eyre!("manifest has no parent directory"))?;
        // Canonicalize so symlinked vendored crate directories (such as those
        // produced by `craneLib.vendorCargoDeps`) are added as real directories
        // rather than dangling symlinks.
        let root = std::fs::canonicalize(raw_root)
            .wrap_err_with(|| format!("canonicalizing package root {}", raw_root.display()))?;
        pkg_roots.insert(package.id.repr.clone(), root.clone());

        if !seen_roots.insert(root.clone()) {
            continue;
        }

        if let Some(store_path) = existing_store_path(store_dir, &root) {
            resolved.insert(root, store_path);
            continue;
        }

        let is_registry = package.source.as_ref().is_some_and(|source| {
            source.repr.starts_with("registry+") || source.repr.starts_with("sparse+")
        });
        let manifest_name = manifest_path
            .file_name()
            .ok_or_else(|| eyre::eyre!("manifest has no file name"))?
            .to_os_string();

        pending.push(PendingPackageSource {
            root,
            manifest_name,
            is_registry,
            name,
        });
    }

    Ok(PartitionedPackageSources {
        pkg_roots,
        resolved,
        pending,
    })
}

fn prepare_package_nar(pending: &PendingPackageSource) -> eyre::Result<PreparedPackageNar> {
    let staged;
    let nar_root = if pending.is_registry {
        pending.root.as_path()
    } else {
        let canonical_manifest = pending.root.join(&pending.manifest_name);
        staged = tempfile::tempdir()?;
        PackageFiles::new(&canonical_manifest)?.stage(staged.path())?;
        staged.path()
    };
    let nar = encode_dir_nar(nar_root)?;
    Ok(PreparedPackageNar {
        root: pending.root.clone(),
        name: pending.name.clone(),
        nar,
    })
}

/// Adds the sources of all `packages` to the Nix store, deduplicated by
/// canonical package root and returning a map from `pkg_id` to `StorePath`.
///
/// A package whose canonical root is already a direct child of `store_dir` is
/// reused directly without NAR encoding or daemon RPC. Remaining packages are
/// staged and NAR-encoded in parallel across CPU cores while completed NARs
/// are streamed into the Nix daemon.
pub async fn add_package_sources<'a, T, I>(
    store: &mut T,
    store_dir: &StoreDir,
    packages: I,
) -> eyre::Result<HashMap<String, StorePath>>
where
    T: DaemonStore,
    I: IntoIterator<Item = (&'a cargo_metadata::Package, String)>,
{
    let PartitionedPackageSources {
        pkg_roots,
        mut resolved,
        pending,
    } = partition_package_sources(store_dir, packages)?;

    if pending.len() == 1 {
        let prepared = prepare_package_nar(&pending[0])?;
        let store_path = add_nar_to_store(store, prepared.nar, &prepared.name).await?;
        resolved.insert(prepared.root, store_path);
    } else if pending.len() > 1 {
        let worker_count = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(4)
            .min(pending.len());
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<eyre::Result<PreparedPackageNar>>(worker_count * 2);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_workers = Arc::clone(&cancel);

        let producer = std::thread::spawn(move || {
            let next_idx = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    let tx = tx.clone();
                    let cancel = &cancel_workers;
                    let pending = &pending;
                    let next_idx = &next_idx;
                    scope.spawn(move || {
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= pending.len() {
                                break;
                            }
                            let res = prepare_package_nar(&pending[idx]);
                            let is_err = res.is_err();
                            if is_err {
                                cancel.store(true, Ordering::Relaxed);
                            }
                            if tx.blocking_send(res).is_err() || is_err {
                                break;
                            }
                        }
                    });
                }
            });
        });

        let mut stream_err: Option<eyre::Report> = None;
        while let Some(item) = rx.recv().await {
            match item {
                Ok(prepared) => match add_nar_to_store(store, prepared.nar, &prepared.name).await {
                    Ok(store_path) => {
                        resolved.insert(prepared.root, store_path);
                    }
                    Err(err) => {
                        cancel.store(true, Ordering::Relaxed);
                        stream_err = Some(err);
                        break;
                    }
                },
                Err(err) => {
                    cancel.store(true, Ordering::Relaxed);
                    stream_err = Some(err);
                    break;
                }
            }
        }
        drop(rx);
        let join_res = producer.join();
        if let Some(err) = stream_err {
            return Err(err);
        }
        join_res.map_err(|_| eyre::eyre!("package source staging thread panicked"))?;
    }

    let mut by_pkg_id = HashMap::with_capacity(pkg_roots.len());
    for (pkg_id, root) in pkg_roots {
        let store_path = resolved
            .get(&root)
            .ok_or_else(|| eyre::eyre!("missing store path for package root {}", root.display()))?
            .clone();
        by_pkg_id.insert(pkg_id, store_path);
    }
    Ok(by_pkg_id)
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

async fn add_nar_to_store<T: DaemonStore>(
    store: &mut T,
    nar: std::fs::File,
    name: &str,
) -> eyre::Result<StorePath> {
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

/// Adds a directory to the store as a content-addressed NAR.
pub async fn add_dir_to_store<T: DaemonStore>(
    store: &mut T,
    dir: &Path,
    name: &str,
) -> eyre::Result<StorePath> {
    // Encode to a file and stream that to the daemon, so a large crate never
    // sits in memory whole.
    let nar = encode_dir_nar(dir)?;
    add_nar_to_store(store, nar, name).await
}

pub async fn add_drv_to_store<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    mut drv: Derivation,
    drv_name: &str,
    kind: DrvKind,
) -> eyre::Result<StorePath> {
    apply_scheduling_env(
        &mut drv,
        kind,
        allow_substitutes(),
        prefer_local_workspace(),
    );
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

    let wrapper_drv_path =
        add_drv_to_store(store, store_dir, wrapper_drv, &drv_name, DrvKind::Trivial).await?;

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

    let path = add_drv_to_store(store, store_dir, drv, &name, DrvKind::Trivial).await?;
    cache.insert(target.clone(), path.clone());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn allow_substitutes_modes() {
        assert_eq!(AllowSubstitutes::from_value(None), AllowSubstitutes::Never);
        assert_eq!(
            AllowSubstitutes::from_value(Some("")),
            AllowSubstitutes::Never
        );
        assert_eq!(
            AllowSubstitutes::from_value(Some("0")),
            AllowSubstitutes::Never
        );
        assert_eq!(
            AllowSubstitutes::from_value(Some("true")),
            AllowSubstitutes::Never
        );
        assert_eq!(
            AllowSubstitutes::from_value(Some("deps")),
            AllowSubstitutes::DepsOnly
        );
        assert_eq!(
            AllowSubstitutes::from_value(Some("1")),
            AllowSubstitutes::All
        );
        assert_eq!(
            AllowSubstitutes::from_value(Some("all")),
            AllowSubstitutes::All
        );

        // Trivial derivations never substitute in any mode.
        assert!(!AllowSubstitutes::Never.allows(DrvKind::Trivial));
        assert!(!AllowSubstitutes::DepsOnly.allows(DrvKind::Trivial));
        assert!(!AllowSubstitutes::All.allows(DrvKind::Trivial));

        // Never disables all derivations.
        assert!(!AllowSubstitutes::Never.allows(DrvKind::Local));
        assert!(!AllowSubstitutes::Never.allows(DrvKind::Dependency));

        // DepsOnly enables substitutes only for third-party deps.
        assert!(!AllowSubstitutes::DepsOnly.allows(DrvKind::Local));
        assert!(AllowSubstitutes::DepsOnly.allows(DrvKind::Dependency));

        // All enables substitutes for both local and dependency crates.
        assert!(AllowSubstitutes::All.allows(DrvKind::Local));
        assert!(AllowSubstitutes::All.allows(DrvKind::Dependency));
    }

    #[test]
    fn scheduling_env_sets_prefer_local_and_allow_substitutes() -> eyre::Result<()> {
        let make_drv = || -> eyre::Result<Derivation> {
            Ok(Derivation {
                name: StorePathName::from_str("demo-0.1.0")?,
                outputs: BTreeMap::new(),
                inputs: BTreeSet::new(),
                platform: PLATFORM.clone(),
                builder: "/bin/sh".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                structured_attrs: None,
            })
        };

        // Trivial drvs (collect, target-env, submit_wrapper) ALWAYS get
        // preferLocalBuild=1 and allowSubstitutes="", even when All is enabled.
        let mut trivial = make_drv()?;
        apply_scheduling_env(&mut trivial, DrvKind::Trivial, AllowSubstitutes::All, false);
        assert_eq!(
            trivial.env.get(b"preferLocalBuild".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );
        assert_eq!(
            trivial.env.get(b"allowSubstitutes".as_slice()),
            Some(&bytes::Bytes::from_static(b""))
        );

        // Local crate with DepsOnly + prefer_local_workspace=true.
        let mut local = make_drv()?;
        apply_scheduling_env(&mut local, DrvKind::Local, AllowSubstitutes::DepsOnly, true);
        assert_eq!(
            local.env.get(b"preferLocalBuild".as_slice()),
            Some(&bytes::Bytes::from_static(b"1"))
        );
        assert_eq!(
            local.env.get(b"allowSubstitutes".as_slice()),
            Some(&bytes::Bytes::from_static(b""))
        );

        // Dependency crate with DepsOnly + prefer_local_workspace=true:
        // substitutes allowed (no allowSubstitutes="" override), and NOT preferLocalBuild.
        let mut dep = make_drv()?;
        apply_scheduling_env(
            &mut dep,
            DrvKind::Dependency,
            AllowSubstitutes::DepsOnly,
            true,
        );
        assert!(!dep.env.contains_key(b"preferLocalBuild".as_slice()));
        assert!(!dep.env.contains_key(b"allowSubstitutes".as_slice()));

        Ok(())
    }

    #[test]
    fn existing_store_path_matches_direct_store_children_only() -> eyre::Result<()> {
        let store_dir = StoreDir::default();

        // Direct child of /nix/store (e.g. craneLib.vendorCargoDeps symlink target).
        let direct = Path::new("/nix/store/00000000000000000000000000000001-serde-1.0.219");
        let parsed = existing_store_path(&store_dir, direct)
            .expect("direct child of store_dir should hit fast path");
        assert_eq!(
            parsed.to_string(),
            "00000000000000000000000000000001-serde-1.0.219"
        );

        // Subdirectory inside a store path must NOT hit the fast path.
        let nested =
            Path::new("/nix/store/00000000000000000000000000000001-workspace/crates/my-crate");
        assert!(existing_store_path(&store_dir, nested).is_none());

        // Path outside the store must NOT hit the fast path.
        let outside = Path::new("/tmp/my-crate");
        assert!(existing_store_path(&store_dir, outside).is_none());

        // Invalid store path name directly under /nix/store must NOT hit the fast path.
        let invalid = Path::new("/nix/store/not-a-valid-store-path");
        assert!(existing_store_path(&store_dir, invalid).is_none());

        Ok(())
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

    #[test]
    fn prepare_package_nar_stages_local_and_registry_crates() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let local_root = dir.path().join("local-crate");
        std::fs::create_dir_all(local_root.join("src"))?;
        std::fs::write(
            local_root.join("Cargo.toml"),
            "[package]\nname = \"local\"\nversion = \"0.1.0\"\n",
        )?;
        std::fs::write(local_root.join("src/lib.rs"), "pub fn hi() {}\n")?;
        std::fs::create_dir_all(local_root.join("target/debug"))?;
        std::fs::write(local_root.join("target/debug/junk"), "ignore me")?;

        let reg_root = dir.path().join("reg-crate");
        std::fs::create_dir_all(reg_root.join("src"))?;
        std::fs::write(
            reg_root.join("Cargo.toml"),
            "[package]\nname = \"reg\"\nversion = \"0.2.0\"\n",
        )?;
        std::fs::write(reg_root.join("src/lib.rs"), "pub fn reg() {}\n")?;

        let pending = [
            PendingPackageSource {
                root: std::fs::canonicalize(&local_root)?,
                manifest_name: OsString::from("Cargo.toml"),
                is_registry: false,
                name: "local-0.1.0-src".to_owned(),
            },
            PendingPackageSource {
                root: std::fs::canonicalize(&reg_root)?,
                manifest_name: OsString::from("Cargo.toml"),
                is_registry: true,
                name: "reg-0.2.0-src".to_owned(),
            },
        ];

        let prepared: Vec<PreparedPackageNar> = std::thread::scope(|scope| {
            let handles: Vec<_> = pending
                .iter()
                .map(|item| scope.spawn(|| prepare_package_nar(item)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("worker thread panicked"))
                .collect::<eyre::Result<Vec<_>>>()
        })?;

        assert_eq!(prepared.len(), 2);
        for item in prepared {
            let decoder = nix_nar::Decoder::new(item.nar)?;
            let mut paths: Vec<String> = decoder
                .entries()?
                .filter_map(|e| e.ok().and_then(|e| e.path).map(|p| p.into_string()))
                .collect();
            paths.sort();
            assert_eq!(paths, ["Cargo.toml", "src", "src/lib.rs"]);
        }
        Ok(())
    }
}
