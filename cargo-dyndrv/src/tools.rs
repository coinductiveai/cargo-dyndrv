use std::{
    collections::BTreeMap,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use color_eyre::eyre::{self, Context as _};
use harmonia_store_path::{StoreDir, StorePath};

use crate::util::CloneBytes;

fn containing_store_path(store_dir: &StoreDir, path: &Path) -> Option<StorePath> {
    let mut components = path.strip_prefix(store_dir.to_path()).ok()?.components();

    let std::path::Component::Normal(part) = components.next()? else {
        return None;
    };
    let store_path = StorePath::from_base_path(part.to_str()?).ok()?;
    Some(store_path)
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub store_path: StorePath,
    pub real_path: PathBuf,
}

impl Tool {
    fn find(store_dir: &StoreDir, tool_name: &str, fallback: Option<&str>) -> eyre::Result<Self> {
        let var_name = tool_name.to_uppercase().replace('-', "_");
        let real_path = if let Some(discovered) = std::env::var_os(var_name) {
            which::which(&discovered).wrap_err_with(|| {
                format!(
                    "could not find tool {}, tried {}",
                    tool_name,
                    discovered.display()
                )
            })?
        } else if let Some(fallback) = fallback {
            fallback.into()
        } else {
            which::which(tool_name)
                .wrap_err_with(|| format!("could not find tool {}", tool_name))?
        };

        let store_path = containing_store_path(store_dir, &real_path)
            .ok_or_else(|| eyre::eyre!("tool {} is not in the Nix store", tool_name))?;

        Ok(Self {
            store_path,
            real_path,
        })
    }

    pub fn path_entry(&self) -> &[u8] {
        // any binary in the nix store should have a parent, it cannot be `/`
        self.real_path.parent().unwrap().as_os_str().as_bytes()
    }
}

pub struct Tools {
    pub rustc: Tool,
    /// From the same toolchain as rustc: it reads rustc's metadata.
    pub clippy_driver: Option<Tool>,
    pub rustdoc: Option<Tool>,
    pub cargo: Tool,
    pub target_cc: Tool,
    pub host_cc: Tool,
    pub target_cxx: Tool,
    pub host_cxx: Tool,
    /// Optional fast linker (e.g. `wild` or `mold`) from `CARGO_DYNDRV_LINKER`.
    pub linker: Option<Tool>,
    pub env_wrap: Tool,
    pub build_wrap: Tool,
    pub target_env: Tool,
    pub test_run: Tool,
    pub collect: Tool,
    pub ln: Tool,
}

/// Returns the rustc arguments to instruct `cc` (gcc or clang) to invoke `linker`.
///
/// Uses `-B<bin_dir>` and `-fuse-ld=<name>`, which works with both GCC and Clang.
pub fn linker_args(linker: &Tool) -> eyre::Result<Vec<String>> {
    let bin_dir = linker.real_path.parent().ok_or_else(|| {
        eyre::eyre!(
            "linker path {} has no parent directory",
            linker.real_path.display()
        )
    })?;
    let file_name = linker
        .real_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            eyre::eyre!(
                "linker path {} has no valid UTF-8 file name",
                linker.real_path.display()
            )
        })?;
    let ld_name = file_name.strip_prefix("ld.").unwrap_or(file_name);
    Ok(vec![
        "-C".to_owned(),
        format!("link-arg=-B{}", bin_dir.display()),
        "-C".to_owned(),
        format!("link-arg=-fuse-ld={ld_name}"),
    ])
}

impl Tools {
    pub fn find(store_dir: &StoreDir) -> eyre::Result<Self> {
        let cc = Tool::find(store_dir, "cc", None)?;
        // This is really CC_FOR_BUILD, but this is what Rust calls it
        let host_cc = Tool::find(store_dir, "host-cc", None).unwrap_or_else(|_| cc.clone());
        let cxx = Tool::find(store_dir, "cxx", None)?;
        // This is really CC_FOR_BUILD, but this is what Rust calls it
        let host_cxx = Tool::find(store_dir, "host-cxx", None).unwrap_or_else(|_| cc.clone());

        let linker = match std::env::var_os("CARGO_DYNDRV_LINKER") {
            Some(val) if !val.is_empty() => {
                Some(Tool::find(store_dir, "cargo-dyndrv-linker", None)?)
            }
            _ => None,
        };

        let rustc = Tool::find(store_dir, "rustc", None)?;
        // Next to rustc, so that a clippy-driver elsewhere on PATH, built by
        // another rustc, is never picked.
        let sibling = |name: &str| {
            let path = rustc.real_path.with_file_name(name);
            path.is_file().then(|| Tool {
                store_path: rustc.store_path.clone(),
                real_path: path,
            })
        };
        let clippy_driver = match std::env::var_os("CLIPPY_DRIVER") {
            Some(val) if !val.is_empty() => Some(Tool::find(store_dir, "clippy-driver", None)?),
            _ => sibling("clippy-driver"),
        };
        let rustdoc = sibling("rustdoc");

        Ok(Self {
            rustc,
            clippy_driver,
            rustdoc,
            cargo: Tool::find(store_dir, "cargo", None)?,
            target_cc: cc,
            host_cc,
            target_cxx: cxx,
            host_cxx,
            linker,
            env_wrap: Tool::find(store_dir, "env-wrap", option_env!("ENV_WRAP"))?,
            build_wrap: Tool::find(store_dir, "build-wrap", option_env!("BUILD_WRAP"))?,
            target_env: Tool::find(store_dir, "target-env", option_env!("TARGET_ENV"))?,
            test_run: Tool::find(store_dir, "test-run", option_env!("TEST_RUN"))?,
            collect: Tool::find(store_dir, "collect", option_env!("COLLECT"))?,
            ln: Tool::find(store_dir, "ln", option_env!("LN"))?,
        })
    }

    pub fn base_environment(&self) -> BTreeMap<Bytes, Bytes> {
        let rustc_bootstrap = std::env::var("RUSTC_BOOTSTRAP").ok();
        base_environment_with(&self.rustc.real_path, rustc_bootstrap.as_deref())
    }
}

fn base_environment_with(rustc: &Path, rustc_bootstrap: Option<&str>) -> BTreeMap<Bytes, Bytes> {
    let mut env = BTreeMap::from([("RUSTC".into(), rustc.clone_bytes())]);
    // rustc inherits `RUSTC_BOOTSTRAP` from cargo's environment (e.g. `-Zbuild-std`
    // or crates using unstable features on a stable toolchain).
    if let Some(value) = rustc_bootstrap {
        env.insert("RUSTC_BOOTSTRAP".into(), value.to_owned().into());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn linker_args_handles_wild_mold_and_ld_prefix() -> eyre::Result<()> {
        let store_path = StorePath::from_str("00000000000000000000000000000000-wild-0.11.0")?;
        let wild = Tool {
            store_path: store_path.clone(),
            real_path: PathBuf::from(
                "/nix/store/00000000000000000000000000000000-wild-0.11.0/bin/wild",
            ),
        };
        assert_eq!(
            linker_args(&wild)?,
            [
                "-C",
                "link-arg=-B/nix/store/00000000000000000000000000000000-wild-0.11.0/bin",
                "-C",
                "link-arg=-fuse-ld=wild",
            ]
        );

        let ld_mold = Tool {
            store_path,
            real_path: PathBuf::from(
                "/nix/store/00000000000000000000000000000000-mold-3.0.0/bin/ld.mold",
            ),
        };
        assert_eq!(
            linker_args(&ld_mold)?,
            [
                "-C",
                "link-arg=-B/nix/store/00000000000000000000000000000000-mold-3.0.0/bin",
                "-C",
                "link-arg=-fuse-ld=mold",
            ]
        );
        Ok(())
    }

    #[test]
    fn base_environment_forwards_rustc_bootstrap_when_set() {
        let rustc = Path::new("/nix/store/000-rustc/bin/rustc");

        let without = base_environment_with(rustc, None);
        assert_eq!(
            without.get(b"RUSTC".as_slice()),
            Some(&Bytes::from_static(b"/nix/store/000-rustc/bin/rustc"))
        );
        assert!(!without.contains_key(b"RUSTC_BOOTSTRAP".as_slice()));

        let with = base_environment_with(rustc, Some("my_crate"));
        assert_eq!(
            with.get(b"RUSTC_BOOTSTRAP".as_slice()),
            Some(&Bytes::from_static(b"my_crate"))
        );
    }
}
